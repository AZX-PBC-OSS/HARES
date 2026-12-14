//! The thermostat setpoint band's deadband and the signed unmet HVAC load
//! it produces, shared by the recording path's `"Unmet HVAC Load (C)"`
//! column and the run metrics' comfort and unmet-hour calculation.
//!
//! One pure, zero-allocation evaluator keeps both consumers on the same
//! band definition: a step is comfortable while the indoor temperature
//! stays inside every active bound widened by half the deadband, and the
//! unmet load is the signed temperature gap by which it misses.

/// The default thermostat setpoint deadband (C): each active band bound
/// widens by half this value, matching the initial indoor temperature's own
/// `setpoint_deadband_c` default and OCHRE's envelope band.
pub const DEFAULT_SETPOINT_DEADBAND_C: f64 = 1.0;

/// One step's signed unmet load and whether every active bound holds.
/// Crossed heating and cooling bounds can produce equal and opposite gaps:
/// their signed sum is zero, but the step is not comfortable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SetpointBandEvaluation {
    pub unmet_load_c: Option<f64>,
    pub is_comfortable: bool,
}

/// Evaluates the active setpoint band once for both output consumers.
pub(crate) fn evaluate_setpoint_band(
    indoor_temp_c: f64,
    deadband_c: f64,
    heating_c: Option<f64>,
    cooling_c: Option<f64>,
) -> SetpointBandEvaluation {
    if !indoor_temp_c.is_finite()
        || !deadband_c.is_finite()
        || deadband_c < 0.0
        || heating_c.is_some_and(|c| !c.is_finite())
        || cooling_c.is_some_and(|c| !c.is_finite())
        || (heating_c.is_none() && cooling_c.is_none())
    {
        return SetpointBandEvaluation {
            unmet_load_c: None,
            is_comfortable: false,
        };
    }
    let half_band_c = deadband_c / 2.0;
    let cooling_gap_c = cooling_c.map_or(0.0, |cooling_c| {
        (indoor_temp_c - (cooling_c + half_band_c)).max(0.0)
    });
    let heating_gap_c = heating_c.map_or(0.0, |heating_c| {
        -((heating_c - half_band_c) - indoor_temp_c).max(0.0)
    });
    SetpointBandEvaluation {
        unmet_load_c: Some(cooling_gap_c + heating_gap_c),
        is_comfortable: cooling_gap_c == 0.0 && heating_gap_c == 0.0,
    }
}

/// The signed unmet HVAC load (C) for one step: how far the indoor
/// temperature sits outside the active heating and cooling setpoint band,
/// widened by half `deadband_c` on each side.
///
/// Negative when the indoor temperature is below the heating bound
/// (`heating_c - deadband_c / 2.0`), positive when it is above the cooling
/// bound (`cooling_c + deadband_c / 2.0`), and exactly `0.0` inside every
/// active bound. `None` when no bound is active (a free-floating home, or
/// every axis disabled), when any input is non-finite, or when `deadband_c`
/// is negative, so the caller writes a null cell rather than a value it
/// cannot trust.
///
/// The active bounds are the thermostat's effective setpoints; a disabled
/// axis reaches this function as `None`, never as its `-999.0`/`+999.0`
/// sentinel. `deadband_c` is the run's validated deadband (finite and
/// non-negative). The evaluation carries no capacity, power, or delivery
/// gate: a home that cannot meet its band reports the full gap.
#[must_use]
pub fn unmet_hvac_load_c(
    indoor_temp_c: f64,
    deadband_c: f64,
    heating_c: Option<f64>,
    cooling_c: Option<f64>,
) -> Option<f64> {
    evaluate_setpoint_band(indoor_temp_c, deadband_c, heating_c, cooling_c).unmet_load_c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_the_band_is_zero() {
        // Indoor strictly inside both bounds.
        assert_eq!(
            unmet_hvac_load_c(21.0, 1.0, Some(20.0), Some(24.0)),
            Some(0.0)
        );
        // On both band edges: the widened bounds are exactly inclusive.
        assert_eq!(
            unmet_hvac_load_c(19.5, 1.0, Some(20.0), Some(24.0)),
            Some(0.0)
        );
        assert_eq!(
            unmet_hvac_load_c(24.5, 1.0, Some(20.0), Some(24.0)),
            Some(0.0)
        );
    }

    #[test]
    fn below_the_heating_bound_is_negative() {
        // 2 C below the widened heating bound of 19.5 C.
        assert_eq!(
            unmet_hvac_load_c(17.5, 1.0, Some(20.0), Some(24.0)),
            Some(-2.0)
        );
    }

    #[test]
    fn above_the_cooling_bound_is_positive() {
        // 1.5 C above the widened cooling bound of 24.5 C.
        assert_eq!(
            unmet_hvac_load_c(26.0, 1.0, Some(20.0), Some(24.0)),
            Some(1.5)
        );
    }

    #[test]
    fn a_zero_deadband_evaluates_the_bare_setpoints() {
        assert_eq!(
            unmet_hvac_load_c(19.0, 0.0, Some(20.0), Some(24.0)),
            Some(-1.0)
        );
        assert_eq!(
            unmet_hvac_load_c(25.0, 0.0, Some(20.0), Some(24.0)),
            Some(1.0)
        );
        assert_eq!(
            unmet_hvac_load_c(22.0, 0.0, Some(20.0), Some(24.0)),
            Some(0.0)
        );
    }

    #[test]
    fn a_zero_degree_setpoint_is_a_real_bound() {
        // A valid 0.0 C active setpoint is a bound, not an absent one.
        assert_eq!(unmet_hvac_load_c(-1.5, 1.0, Some(0.0), None), Some(-1.0));
        assert_eq!(unmet_hvac_load_c(0.0, 1.0, Some(0.0), None), Some(0.0));
    }

    #[test]
    fn a_single_active_axis_evaluates_alone() {
        // Heating only.
        assert_eq!(unmet_hvac_load_c(15.0, 2.0, Some(20.0), None), Some(-4.0));
        // Cooling only.
        assert_eq!(unmet_hvac_load_c(30.0, 2.0, None, Some(26.0)), Some(3.0));
    }

    #[test]
    fn crossed_bands_distinguish_the_signed_load_from_comfort() {
        let evaluation = evaluate_setpoint_band(21.0, 1.0, Some(22.0), Some(20.0));
        assert_eq!(evaluation.unmet_load_c, Some(0.0));
        assert!(!evaluation.is_comfortable);
        assert_eq!(
            unmet_hvac_load_c(21.0, 1.0, Some(22.0), Some(20.0)),
            Some(0.0),
            "the signed gaps cancel without making either bound satisfied"
        );
    }

    #[test]
    fn no_active_bound_is_none() {
        assert_eq!(unmet_hvac_load_c(21.0, 1.0, None, None), None);
    }

    #[test]
    fn non_finite_inputs_are_none() {
        for indoor in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                unmet_hvac_load_c(indoor, 1.0, Some(20.0), Some(24.0)),
                None,
                "indoor {indoor}"
            );
        }
        for bound in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                unmet_hvac_load_c(21.0, 1.0, Some(bound), Some(24.0)),
                None,
                "heating bound {bound}"
            );
            assert_eq!(
                unmet_hvac_load_c(21.0, 1.0, Some(20.0), Some(bound)),
                None,
                "cooling bound {bound}"
            );
        }
        for deadband in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                unmet_hvac_load_c(21.0, deadband, Some(20.0), Some(24.0)),
                None,
                "deadband {deadband}"
            );
        }
    }

    #[test]
    fn negative_deadband_is_none() {
        let evaluation = evaluate_setpoint_band(21.0, -0.5, Some(20.0), Some(24.0));
        assert_eq!(evaluation.unmet_load_c, None);
        assert!(!evaluation.is_comfortable);
        assert_eq!(unmet_hvac_load_c(21.0, -1.0, Some(20.0), Some(24.0)), None);
    }
}
