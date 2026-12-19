//! Shared crankcase heater defaults and power equation.
//!
//! The crankcase heater is a standby resistive load that keeps the
//! compressor sump warm whenever the outdoor air is cold and the shared
//! compressor is not running. The equation follows EnergyPlus and
//! OpenStudio-HPXML: the rated draw is scaled by an optional outdoor
//! temperature capacity curve and by the fraction of the step the
//! compressor is off. A heat pump's heating and cooling sides share one
//! physical compressor, so the heater sees the larger of the two runtime
//! fractions.

/// Default crankcase heater rated power for air-source heat pumps and
/// central air conditioners (W).
pub const DEFAULT_CRANKCASE_HEATER_W: f64 = 50.0;
/// Default crankcase heater rated power for mini-split heat pumps (W).
pub const DEFAULT_MSHP_CRANKCASE_HEATER_W: f64 = 15.0;
/// Default crankcase activation threshold for air-source heat pumps (C).
pub const ASHP_CRANKCASE_HEATER_THRESHOLD_C: f64 = 10.0;
/// Default crankcase activation threshold for mini-split heat pumps (C).
pub const MSHP_CRANKCASE_HEATER_THRESHOLD_C: f64 = 0.0;
/// Default crankcase activation threshold for a directly constructed
/// central air conditioner (C).
pub const DEFAULT_CRANKCASE_HEATER_THRESHOLD_C: f64 = 12.8;
/// HPXML central air conditioner crankcase activation threshold (C).
pub const HPXML_CRANKCASE_HEATER_THRESHOLD_C: f64 = 12.78;

/// Crankcase heater electrical draw (W).
///
/// Draws nothing when the heater is disabled (`rated_w <= 0.0`) or the
/// outdoor air has reached the activation threshold. Below the threshold
/// the rated draw is scaled by the optional quadratic capacity curve
/// `[c0, c1, c2]` evaluated at `outdoor_temp_c`, clamped non-negative, and
/// by the fraction of the step the shared compressor is off
/// (`1 - max(heating_rtf, cooling_rtf)`).
#[must_use]
pub fn crankcase_power_w(
    rated_w: f64,
    threshold_c: f64,
    capacity_curve: Option<[f64; 3]>,
    outdoor_temp_c: f64,
    heating_rtf: f64,
    cooling_rtf: f64,
) -> f64 {
    if !rated_w.is_finite()
        || rated_w <= 0.0
        || !outdoor_temp_c.is_finite()
        || threshold_c.is_nan()
        || outdoor_temp_c >= threshold_c
    {
        return 0.0;
    }
    let curve_factor = match capacity_curve {
        Some([c0, c1, c2]) => {
            let t = outdoor_temp_c;
            (c0 + c1 * t + c2 * t * t).max(0.0)
        }
        None => 1.0,
    };
    let curve_w = rated_w * curve_factor;
    let compressor_rtf = heating_rtf.max(cooling_rtf).clamp(0.0, 1.0);
    curve_w * (1.0 - compressor_rtf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_cutoff_stops_draw_at_and_above_threshold() {
        assert_eq!(
            crankcase_power_w(50.0, 10.0, None, 10.0, 0.0, 0.0),
            0.0,
            "outdoor temperature at the threshold disables the heater"
        );
        assert_eq!(
            crankcase_power_w(50.0, 10.0, None, 15.0, 0.0, 0.0),
            0.0,
            "outdoor temperature above the threshold disables the heater"
        );
        assert_eq!(
            crankcase_power_w(50.0, 10.0, None, 5.0, 0.0, 0.0),
            50.0,
            "outdoor temperature below the threshold draws the rated power"
        );
        assert_eq!(
            crankcase_power_w(50.0, f64::NAN, None, 5.0, 0.0, 0.0),
            0.0,
            "a non-finite threshold fails closed"
        );
    }

    #[test]
    fn capacity_curve_negative_result_clamps_to_zero() {
        let curve = Some([1.0, -1.0, 0.0]);
        // At 5 C the quadratic evaluates to -4, clamped to 0 rather than
        // producing negative electric draw.
        assert_eq!(crankcase_power_w(50.0, 10.0, curve, 5.0, 0.0, 0.0), 0.0);
        // At -2 C the same curve evaluates to 3, so the draw is 150 W.
        assert_eq!(crankcase_power_w(50.0, 10.0, curve, -2.0, 0.0, 0.0), 150.0);
    }

    #[test]
    fn interlock_uses_max_of_heating_and_cooling_runtime_fractions() {
        assert_eq!(
            crankcase_power_w(50.0, 10.0, None, 5.0, 0.2, 0.6),
            20.0,
            "the shared compressor's cooling runtime suppresses the heater"
        );
        let heating_suppressed = crankcase_power_w(50.0, 10.0, None, 5.0, 0.7, 0.2);
        assert!(
            (heating_suppressed - 15.0).abs() < 1e-12,
            "the shared compressor's heating runtime suppresses the heater; got {heating_suppressed}"
        );
        assert_eq!(
            crankcase_power_w(50.0, 10.0, None, 5.0, 0.5, 0.5),
            25.0,
            "equal runtime fractions are not summed"
        );
    }

    #[test]
    fn zero_or_negative_rated_power_draws_nothing() {
        for rated in [0.0, -50.0, f64::NAN] {
            assert_eq!(
                crankcase_power_w(rated, 10.0, None, -5.0, 0.0, 0.0),
                0.0,
                "rated power {rated} must draw nothing"
            );
        }
    }
}
