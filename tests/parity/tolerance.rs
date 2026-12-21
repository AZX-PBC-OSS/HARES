use std::fmt;

/// Zone temperature MAE bound for 1-hour dynamic cycling windows.
///
/// BESTEST envelope conformance uses ±1 °C for annual means; 0.6 °C covers the
/// observed 0.14-0.55 °C band across all fixtures while still flagging an
/// order-of-magnitude regression in the thermal solver. Pending upstream
/// physics fixes for BESTEST conformance and its dependencies.
pub const ZONE_TEMP_CONDITIONED_C_MAE_MAX: f64 = 0.6;
pub const ZONE_TEMP_UNCONDITIONED_C_MAE_MAX: f64 = 0.5;
/// Relative HVAC energy tolerance over short (≤1 h) dynamic-cycling windows.
///
/// Single-cycle phase offsets between HARES and OCHRE routinely shift integrated
/// energy by 5-25 % for fixtures whose duration barely exceeds the on-time of
/// one compressor cycle. Tighter bands require ≥24 h windows (see sibling test
/// `tests/conditioned_oracle.rs::conditioned_dynamic_spring_72h` at 15 %/72 h).
pub const SHORT_WINDOW_HVAC_ENERGY_REL_PCT_MAX: f64 = 25.0;
/// Relative water-heater energy tolerance, the tight default the whole
/// corpus keeps. Short-window fixtures evaluate it too: a fixture whose
/// tank never fires still pins a zero against a zero reference, and a
/// fixture with a documented divergence carries its own
/// `ToleranceBand::RecordedDivergence` rule in `metrics.rs`.
pub const ANNUAL_WATER_HEATER_ENERGY_REL_PCT_MAX: f64 = 0.5;
pub const SHORT_WINDOW_TOTAL_SITE_ENERGY_REL_PCT_MAX: f64 = 25.0;
/// Peak HVAC power relative tolerance for short-window fixtures.
///
/// The step-0 ideal-capacity back-solve now uses the steady-state DC gain of
/// the state-space model instead of a one-step back-solve from the
/// cold-start state. This eliminates the single-transient overshoot that
/// previously dominated the instantaneous peak in high-R envelopes, allowing
/// the tolerance to tighten from 80% to 20%.
pub const PEAK_HVAC_POWER_REL_PCT_MAX: f64 = 20.0;
/// EV state-of-charge MAE bound, the absolute fraction the two vehicle
/// models may differ by across a window. OCHRE models a heaterless pack
/// with no thermal state, so the HARES vehicle's preconditioning is forced
/// off for every EV fixture; the residual is the charging-control offset
/// alone.
pub const EV_SOC_MAE_ABS_MAX: f64 = 0.01;

/// A metric's tolerance band. `AbsoluteMae` bounds the mean absolute
/// error of two equal-length series, `RelativePercent` bounds a single
/// derived value's relative deviation, `RecordedDivergence` locks a
/// documented, intentional divergence to a recorded pair rather than
/// pretending the two sides agree, and `RecordedAbsoluteMae` applies the
/// same two-sided drift discipline to a residual with no scalar pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToleranceBand {
    AbsoluteMae {
        max_abs: f64,
    },
    RelativePercent {
        max_percent: f64,
    },
    /// Two-sided drift lock for a documented, intentional divergence from
    /// OCHRE (matching `tests/python/ochre_records.py` RECORD_REL_MARGIN =
    /// 0.02). Both the actual and reference values must remain within
    /// `max_drift_percent` of their recorded values independently, so a
    /// collapse of either side toward the other fails as loudly as a
    /// blow-up.
    RecordedDivergence {
        recorded_actual: f64,
        recorded_reference: f64,
        max_drift_percent: f64,
    },
    /// Two-sided drift lock for an absolute-MAE residual whose two input
    /// series do not reduce to an independent actual/reference scalar pair.
    RecordedAbsoluteMae {
        recorded_mae: f64,
        max_drift_percent: f64,
    },
}

impl ToleranceBand {
    /// The band's bound in its deviation's unit: the absolute MAE, the
    /// relative percent, or the recorded-divergence percent.
    #[must_use]
    pub fn max_deviation(&self) -> f64 {
        match *self {
            Self::AbsoluteMae { max_abs } => max_abs,
            Self::RelativePercent { max_percent } => max_percent,
            Self::RecordedDivergence {
                max_drift_percent, ..
            }
            | Self::RecordedAbsoluteMae {
                max_drift_percent, ..
            } => max_drift_percent,
        }
    }
}

/// The outcome of evaluating one metric against its band: the observed
/// deviation the band bounds, the two observed series values a
/// recorded-divergence lock keeps, and whether the band held.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricCheck {
    pub metric: &'static str,
    pub band: ToleranceBand,
    /// The observed deviation: the MAE for an absolute band, the relative
    /// percent for a relative band, and the recorded drift for either kind
    /// of recorded band (the larger side's drift for a recorded pair).
    pub deviation: f64,
    /// The observed values behind a recorded band, present for those bands
    /// so `summary_line` can report the measurement and its record.
    pub recorded_pair: Option<(f64, f64)>,
    pub passed: bool,
}

impl MetricCheck {
    #[must_use]
    pub fn summary_line(&self) -> String {
        let status = if self.passed { "PASS" } else { "FAIL" };
        if let (
            ToleranceBand::RecordedDivergence {
                recorded_actual,
                recorded_reference,
                max_drift_percent,
            },
            Some((actual, reference)),
        ) = (self.band, self.recorded_pair)
        {
            let actual_drift = relative_percent_deviation(actual, recorded_actual);
            let reference_drift = relative_percent_deviation(reference, recorded_reference);
            let raw = relative_percent_deviation(actual, reference);
            return format!(
                "{status} {:<34} actual={actual:.4} (recorded {recorded_actual:.4}, drift \
                 {actual_drift:.2}%) ref={reference:.4} (recorded {recorded_reference:.4}, drift \
                 {reference_drift:.2}%) raw_divergence={raw:+.2}% (recorded divergence <= \
                 {max_drift_percent:.2}% drift)",
                self.metric
            );
        }
        if let (
            ToleranceBand::RecordedAbsoluteMae {
                recorded_mae,
                max_drift_percent,
            },
            Some((measured, recorded)),
        ) = (self.band, self.recorded_pair)
        {
            let drift = relative_percent_deviation(measured, recorded);
            return format!(
                "{status} {:<34} measured_mae={measured:.6} (recorded {recorded_mae:.6}, drift \
                 {drift:.2}%; <= {max_drift_percent:.2}%)",
                self.metric
            );
        }
        format!(
            "{status} {:<34} deviation={:.6} allowed={:.6} ({})",
            self.metric,
            self.deviation,
            self.band.max_deviation(),
            self.band
        )
    }
}

impl fmt::Display for ToleranceBand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AbsoluteMae { max_abs } => write!(f, "MAE absolute <= {max_abs:.6}"),
            Self::RelativePercent { max_percent } => {
                write!(f, "relative <= {max_percent:.6}%")
            }
            Self::RecordedDivergence {
                recorded_actual,
                recorded_reference,
                max_drift_percent,
            } => write!(
                f,
                "recorded divergence <= {max_drift_percent:.2}% (actual recorded \
                 {recorded_actual:.4}, reference recorded {recorded_reference:.4})"
            ),
            Self::RecordedAbsoluteMae {
                recorded_mae,
                max_drift_percent,
            } => write!(
                f,
                "recorded absolute MAE <= {max_drift_percent:.2}% drift (recorded {recorded_mae:.6})"
            ),
        }
    }
}

/// Bounds the mean absolute error of two equal-length finite series. Any
/// empty, unequal-length, or non-finite input returns `INFINITY`, so the
/// check fails closed rather than truncating or skipping.
#[must_use]
pub fn check_absolute_mae(
    metric: &'static str,
    actual: &[f64],
    reference: &[f64],
    max_abs: f64,
) -> MetricCheck {
    let deviation = mae(actual, reference);
    let passed = deviation.is_finite() && max_abs.is_finite() && deviation <= max_abs;
    MetricCheck {
        metric,
        band: ToleranceBand::AbsoluteMae { max_abs },
        deviation,
        recorded_pair: None,
        passed,
    }
}

/// Bounds the relative percent deviation of one finite value against
/// another. A non-finite input returns `INFINITY` and fails closed.
#[must_use]
pub fn check_relative_percent(
    metric: &'static str,
    actual: f64,
    reference: f64,
    max_percent: f64,
) -> MetricCheck {
    let deviation = relative_percent_deviation(actual, reference);
    let passed = deviation.is_finite() && max_percent.is_finite() && deviation <= max_percent;
    MetricCheck {
        metric,
        band: ToleranceBand::RelativePercent { max_percent },
        deviation,
        recorded_pair: None,
        passed,
    }
}

/// Locks an absolute-MAE residual to its recorded value in either direction.
/// This is for a documented divergence where the two series produce one
/// residual rather than independent actual/reference scalar anchors.
#[must_use]
pub fn check_recorded_absolute_mae(
    metric: &'static str,
    actual: &[f64],
    reference: &[f64],
    recorded_mae: f64,
    max_drift_percent: f64,
) -> MetricCheck {
    let measured_mae = mae(actual, reference);
    let drift = relative_percent_deviation(measured_mae, recorded_mae);
    let passed = measured_mae.is_finite()
        && recorded_mae.is_finite()
        && recorded_mae >= 0.0
        && max_drift_percent.is_finite()
        && max_drift_percent >= 0.0
        && drift.is_finite()
        && drift <= max_drift_percent;
    MetricCheck {
        metric,
        band: ToleranceBand::RecordedAbsoluteMae {
            recorded_mae,
            max_drift_percent,
        },
        deviation: drift,
        recorded_pair: Some((measured_mae, recorded_mae)),
        passed,
    }
}

/// Locks a documented divergence to its recorded pair: both observed
/// values must stay within `max_drift_percent` of their recorded anchors
/// independently. A non-finite input, a negative margin, or a deviation
/// beyond floating-point epsilon from a zero anchor fails closed.
#[must_use]
pub fn check_recorded_divergence(
    metric: &'static str,
    actual: f64,
    reference: f64,
    recorded_actual: f64,
    recorded_reference: f64,
    max_drift_percent: f64,
) -> MetricCheck {
    let actual_drift = relative_percent_deviation(actual, recorded_actual);
    let reference_drift = relative_percent_deviation(reference, recorded_reference);
    let passed = actual.is_finite()
        && reference.is_finite()
        && recorded_actual.is_finite()
        && recorded_reference.is_finite()
        && max_drift_percent.is_finite()
        && max_drift_percent >= 0.0
        && actual_drift.is_finite()
        && reference_drift.is_finite()
        && actual_drift <= max_drift_percent
        && reference_drift <= max_drift_percent;
    MetricCheck {
        metric,
        band: ToleranceBand::RecordedDivergence {
            recorded_actual,
            recorded_reference,
            max_drift_percent,
        },
        deviation: actual_drift.max(reference_drift),
        recorded_pair: Some((actual, reference)),
        passed,
    }
}

/// The mean absolute error of two equal-length finite series, or
/// `INFINITY` for any empty, unequal-length, or non-finite input. Never
/// truncates to the shorter series: a length mismatch is a comparison bug
/// that must surface, not a residual to average over.
#[must_use]
pub fn mae(actual: &[f64], reference: &[f64]) -> f64 {
    if actual.is_empty() || actual.len() != reference.len() {
        return f64::INFINITY;
    }
    if actual
        .iter()
        .chain(reference.iter())
        .any(|value| !value.is_finite())
    {
        return f64::INFINITY;
    }

    let sum_abs = actual
        .iter()
        .zip(reference.iter())
        .map(|(a, r)| (a - r).abs())
        .sum::<f64>();
    sum_abs / actual.len() as f64
}

/// The relative percent deviation of `actual` from `reference`, or
/// `INFINITY` when either input is non-finite. A zero `reference` accepts
/// only an `actual` within floating-point epsilon of zero; any larger
/// deviation from a zero anchor is infinite.
#[must_use]
pub fn relative_percent_deviation(actual: f64, reference: f64) -> f64 {
    if !actual.is_finite() || !reference.is_finite() {
        return f64::INFINITY;
    }
    let denom = reference.abs();
    if denom <= f64::EPSILON {
        if actual.abs() <= f64::EPSILON {
            0.0
        } else {
            f64::INFINITY
        }
    } else {
        ((actual - reference).abs() / denom) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mae_averages_absolute_differences() {
        let check = check_absolute_mae("m", &[1.0, 2.0, 3.0], &[1.0, 4.0, 3.0], 1.0);
        assert!(check.passed, "{}", check.summary_line());
        assert!((check.deviation - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn mae_fails_closed_on_empty_slices() {
        assert_eq!(mae(&[], &[]), f64::INFINITY);
        assert_eq!(mae(&[1.0], &[]), f64::INFINITY);
        assert_eq!(mae(&[], &[1.0]), f64::INFINITY);
        assert!(!check_absolute_mae("m", &[], &[], 1.0).passed);
    }

    #[test]
    fn mae_fails_closed_on_unequal_lengths() {
        assert_eq!(mae(&[1.0, 2.0], &[1.0]), f64::INFINITY);
        assert!(!check_absolute_mae("m", &[1.0, 2.0], &[1.0], 100.0).passed);
    }

    #[test]
    fn mae_fails_closed_on_non_finite_inputs() {
        assert_eq!(mae(&[f64::NAN], &[0.0]), f64::INFINITY);
        assert_eq!(mae(&[0.0], &[f64::INFINITY]), f64::INFINITY);
        assert!(!check_absolute_mae("m", &[f64::NAN], &[0.0], 1.0).passed);
        assert!(!check_absolute_mae("m", &[0.0], &[0.0], f64::INFINITY).passed);
    }

    #[test]
    fn relative_percent_deviation_fails_closed_on_non_finite_inputs() {
        assert_eq!(relative_percent_deviation(f64::NAN, 1.0), f64::INFINITY);
        assert_eq!(
            relative_percent_deviation(1.0, f64::INFINITY),
            f64::INFINITY
        );
        assert!(!check_relative_percent("m", f64::NAN, 1.0, 1.0).passed);
        assert!(!check_relative_percent("m", 1.0, 1.0, f64::INFINITY).passed);
    }

    #[test]
    fn relative_percent_deviation_enforces_the_zero_anchor_epsilon_boundary() {
        assert_eq!(relative_percent_deviation(0.0, 0.0), 0.0);
        assert_eq!(relative_percent_deviation(f64::EPSILON, 0.0), 0.0);
        assert_eq!(
            relative_percent_deviation(2.0 * f64::EPSILON, 0.0),
            f64::INFINITY
        );
        assert_eq!(relative_percent_deviation(0.5, 0.0), f64::INFINITY);
        assert!(!check_relative_percent("m", 0.5, 0.0, 100.0).passed);
    }

    #[test]
    fn recorded_absolute_mae_locks_both_drift_directions() {
        let actual = [1.0, 2.0, 3.0];
        let reference = [1.0, 4.0, 3.0];
        let recorded = 2.0 / 3.0;
        let exact = check_recorded_absolute_mae("m", &actual, &reference, recorded, 2.0);
        assert!(exact.passed, "{}", exact.summary_line());
        assert!(exact.summary_line().contains("measured_mae="));

        let upward = check_recorded_absolute_mae("m", &actual, &reference, 0.65, 2.0);
        assert!(!upward.passed, "{}", upward.summary_line());
        let downward = check_recorded_absolute_mae("m", &actual, &reference, 0.69, 2.0);
        assert!(!downward.passed, "{}", downward.summary_line());
    }

    #[test]
    fn recorded_absolute_mae_fails_closed_on_invalid_inputs() {
        let actual = [1.0, 2.0, 3.0];
        let reference = [1.0, 4.0, 3.0];
        assert!(!check_recorded_absolute_mae("m", &actual, &reference, 0.65, -1.0).passed);
        assert!(!check_recorded_absolute_mae("m", &actual, &reference, -0.65, 2.0).passed);
        assert!(!check_recorded_absolute_mae("m", &actual, &reference, f64::NAN, 2.0).passed);
        assert!(!check_recorded_absolute_mae("m", &actual, &reference, 0.65, f64::INFINITY).passed);
        assert!(!check_recorded_absolute_mae("m", &[], &[], 0.0, 2.0).passed);
        assert!(!check_recorded_absolute_mae("m", &[f64::NAN], &[0.0], 0.0, 2.0).passed);
        assert!(!check_recorded_absolute_mae("m", &[0.5], &[0.0], 0.0, 100.0).passed);
    }

    #[test]
    fn recorded_divergence_accepts_exact_match() {
        let check = check_recorded_divergence("m", 10.0, 10.0, 10.0, 10.0, 2.0);
        assert!(check.passed, "{}", check.summary_line());
        assert_eq!(check.deviation, 0.0);
    }

    #[test]
    fn recorded_divergence_accepts_inclusive_drift_edges() {
        // Both sides sit exactly on the 2.0% bound; the bound is inclusive.
        let check = check_recorded_divergence("m", 10.2, 9.8, 10.0, 10.0, 2.0);
        assert!(check.passed, "{}", check.summary_line());
        assert!(check.deviation <= 2.0, "{}", check.summary_line());
    }

    #[test]
    fn recorded_divergence_rejects_upward_drift() {
        let check = check_recorded_divergence("m", 10.5, 10.0, 10.0, 10.0, 2.0);
        assert!(!check.passed, "{}", check.summary_line());
    }

    #[test]
    fn recorded_divergence_rejects_downward_collapse_toward_reference() {
        // The actual side collapsing from 10 onto the reference at 5 must
        // fail even though the raw divergence between the two sides is zero.
        let check = check_recorded_divergence("m", 5.0, 5.0, 10.0, 5.0, 2.0);
        assert!(!check.passed, "{}", check.summary_line());
    }

    #[test]
    fn recorded_divergence_rejects_independent_reference_drift() {
        let check = check_recorded_divergence("m", 10.0, 10.5, 10.0, 10.0, 2.0);
        assert!(!check.passed, "{}", check.summary_line());
    }

    #[test]
    fn recorded_divergence_rejects_non_finite_inputs() {
        assert!(!check_recorded_divergence("m", f64::NAN, 10.0, 10.0, 10.0, 2.0).passed);
        assert!(!check_recorded_divergence("m", 10.0, f64::INFINITY, 10.0, 10.0, 2.0).passed);
        assert!(!check_recorded_divergence("m", 10.0, 10.0, f64::NAN, 10.0, 2.0).passed);
        assert!(!check_recorded_divergence("m", 10.0, 10.0, 10.0, f64::INFINITY, 2.0).passed);
        assert!(!check_recorded_divergence("m", 10.0, 10.0, 10.0, 10.0, f64::NAN).passed);
        assert!(!check_recorded_divergence("m", 10.0, 10.0, 10.0, 10.0, f64::INFINITY).passed);
    }

    #[test]
    fn recorded_divergence_rejects_negative_margin() {
        assert!(!check_recorded_divergence("m", 10.0, 10.0, 10.0, 10.0, -1.0).passed);
    }

    #[test]
    fn recorded_divergence_rejects_nonzero_deviation_from_zero_recorded() {
        let check = check_recorded_divergence("m", 0.5, 0.0, 0.0, 0.0, 100.0);
        assert!(!check.passed, "{}", check.summary_line());
    }

    #[test]
    fn recorded_divergence_summary_reports_both_sides_and_the_lock() {
        let line = check_recorded_divergence("m", 10.0, 11.0, 10.0, 11.0, 2.0).summary_line();
        assert!(line.contains("recorded divergence"), "{line}");
        assert!(line.contains("actual="), "{line}");
        assert!(line.contains("ref="), "{line}");
        assert!(line.contains("raw_divergence="), "{line}");
    }
}
