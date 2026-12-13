//! HVI Publication 920 / CAN-CSA C439 recovery effectiveness derivation.
//!
//! Converts the rated sensible and total recovery metrics published for
//! residential HRVs and ERVs (`SRE`, `ASRE`, `TRE`, `ATRE`) into the core
//! sensible and latent effectiveness the equipment model applies at each
//! timestep.
//!
//! The rated metrics are measured with the fan's own power added to the
//! airstream, so they are apparent efficiencies rather than core effectiveness.
//! Inverting them recovers the core value:
//!
//! * the fan power splits evenly between the supply and exhaust streams
//!   (`P_sup = P_exh = 0.5 * P_fan`);
//! * the sensible effectiveness is derived at the heating rating condition,
//!   where the supply-to-exhaust temperature span is largest, and then applied
//!   to the cooling condition to locate the core outlet;
//! * the apparent total (enthalpy) effectiveness is derived at the cooling
//!   rating condition, where the supply and exhaust airstreams differ in both
//!   temperature and humidity ratio, and the latent effectiveness follows from
//!   the after-fan outlet humidity ratio.
//!
//! Every quantity is SI: temperatures in degrees Celsius, humidity ratios in
//! kg/kg dry air, enthalpy in J/kg dry air, flow in m^3/s, and power in W. The
//! derivation is allocation-free and returns a typed error rather than
//! silently clamping a physically impossible result.

use crate::air_properties::moist_air_density_kg_m3;
use crate::constants::{CP_DRY_AIR_J_KG_K, SEA_LEVEL_PRESSURE_PA};
use crate::psychrometrics::{humidity_ratio_from_enthalpy, moist_air_enthalpy};

/// Fraction of the total rated fan power carried by each airstream.
///
/// HVI Publication 920 rates a balanced unit, so the supply and exhaust
/// streams absorb half of the total fan power each.
const FAN_POWER_SPLIT: f64 = 0.5;

/// Supply dry-bulb temperature at the HVI/CSA C439 heating rating condition
/// [°C].
const HEATING_SUPPLY_TEMP_C: f64 = 0.0;
/// Supply humidity ratio at the heating rating condition [kg/kg dry air].
const HEATING_SUPPLY_HUMIDITY_RATIO: f64 = 0.0028;
/// Exhaust dry-bulb temperature at the heating rating condition [°C].
const HEATING_EXHAUST_TEMP_C: f64 = 22.0;

/// Supply dry-bulb temperature at the HVI/CSA C439 cooling rating condition
/// [°C].
const COOLING_SUPPLY_TEMP_C: f64 = 35.0;
/// Supply humidity ratio at the cooling rating condition [kg/kg dry air].
const COOLING_SUPPLY_HUMIDITY_RATIO: f64 = 0.0178;
/// Exhaust dry-bulb temperature at the cooling rating condition [°C].
const COOLING_EXHAUST_TEMP_C: f64 = 24.0;
/// Exhaust humidity ratio at the cooling rating condition [kg/kg dry air].
const COOLING_EXHAUST_HUMIDITY_RATIO: f64 = 0.0092;

/// Rated sensible recovery efficiency on the HVI/CSA C439 sensible axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SensibleRecoveryRating {
    /// Standard sensible recovery efficiency (`SRE`).
    Sre(f64),
    /// Adjusted sensible recovery efficiency (`ASRE`), which already credits
    /// the supply fan's power to the supply airstream.
    Asre(f64),
}

/// Rated total (enthalpy) recovery efficiency on the HVI/CSA C439 total axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TotalRecoveryRating {
    /// Standard total recovery efficiency (`TRE`).
    Tre(f64),
    /// Adjusted total recovery efficiency (`ATRE`), which already credits the
    /// fan power to both airstreams.
    Atre(f64),
}

/// Core sensible and latent recovery effectiveness derived from rated metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DerivedRecoveryEffectiveness {
    /// Core sensible effectiveness in `[0, 1]`.
    pub sensible: f64,
    /// Core latent effectiveness in `[0, 1]`. Zero for an HRV and for a rating
    /// whose raw latent effectiveness fell below zero.
    pub latent: f64,
    /// True when the raw latent effectiveness was negative and was clamped to
    /// zero, so the caller can warn that the rating is physically inconsistent.
    pub latent_clamped_zero: bool,
}

/// Failure to derive core effectiveness from rated recovery metrics.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RecoveryDerivationError {
    /// An input was not finite.
    #[error("{field} must be finite, got {value}")]
    NonFiniteInput {
        /// Name of the offending input.
        field: &'static str,
        /// The non-finite value.
        value: f64,
    },
    /// The airflow rate was negative.
    #[error("flow rate must be non-negative, got {flow_rate_m3_s} m^3/s")]
    NegativeFlowRate {
        /// The negative flow rate.
        flow_rate_m3_s: f64,
    },
    /// The total fan power was negative.
    #[error("total fan power must be non-negative, got {total_fan_power_w} W")]
    NegativeFanPower {
        /// The negative fan power.
        total_fan_power_w: f64,
    },
    /// The derived core sensible effectiveness fell outside `[0, 1]`.
    #[error("derived sensible effectiveness {sensible} is outside [0, 1]")]
    SensibleEffectivenessOutOfRange {
        /// The out-of-range derived sensible effectiveness.
        sensible: f64,
    },
    /// The derived apparent total effectiveness fell outside `[0, 1]`.
    #[error("derived total effectiveness {total_apparent} is outside [0, 1]")]
    TotalEffectivenessOutOfRange {
        /// The out-of-range derived apparent total effectiveness.
        total_apparent: f64,
    },
    /// The derived latent effectiveness exceeded one.
    #[error("derived latent effectiveness {latent} exceeds 1.0")]
    LatentEffectivenessExceedsOne {
        /// The out-of-range derived latent effectiveness.
        latent: f64,
    },
}

/// Derive core sensible and latent effectiveness from HVI/CSA C439 rated
/// recovery metrics.
///
/// `total` is `None` for an HRV, whose latent effectiveness is zero, and
/// `Some` for an ERV. `flow_rate_m3_s` and `total_fan_power_w` are the rated
/// airflow and total (supply plus exhaust) fan power.
///
/// A zero airflow returns zero effectiveness without dividing by zero. Every
/// other input is validated, and a physically impossible derivation (a core
/// effectiveness outside `[0, 1]`, or a latent effectiveness above one) is
/// returned as an error rather than silently clamped. A raw latent
/// effectiveness below zero is the one value clamped, to zero, and
/// [`DerivedRecoveryEffectiveness::latent_clamped_zero`] reports it.
pub fn derive_hrv_erv_effectiveness(
    sensible: SensibleRecoveryRating,
    total: Option<TotalRecoveryRating>,
    flow_rate_m3_s: f64,
    total_fan_power_w: f64,
) -> Result<DerivedRecoveryEffectiveness, RecoveryDerivationError> {
    let flow_rate_m3_s = finite(flow_rate_m3_s, "flow rate")?;
    let total_fan_power_w = finite(total_fan_power_w, "total fan power")?;
    if flow_rate_m3_s < 0.0 {
        return Err(RecoveryDerivationError::NegativeFlowRate { flow_rate_m3_s });
    }
    if total_fan_power_w < 0.0 {
        return Err(RecoveryDerivationError::NegativeFanPower { total_fan_power_w });
    }

    let (sensible_rating, sensible_is_adjusted) = match sensible {
        SensibleRecoveryRating::Sre(value) => {
            (finite(value, "sensible recovery efficiency")?, false)
        }
        SensibleRecoveryRating::Asre(value) => (
            finite(value, "adjusted sensible recovery efficiency")?,
            true,
        ),
    };
    let total_rating = match total {
        Some(TotalRecoveryRating::Tre(value)) => {
            Some((finite(value, "total recovery efficiency")?, false))
        }
        Some(TotalRecoveryRating::Atre(value)) => {
            Some((finite(value, "adjusted total recovery efficiency")?, true))
        }
        None => None,
    };

    if flow_rate_m3_s == 0.0 {
        return Ok(DerivedRecoveryEffectiveness {
            sensible: 0.0,
            latent: 0.0,
            latent_clamped_zero: false,
        });
    }

    let fan_power_per_stream_w = FAN_POWER_SPLIT * total_fan_power_w;

    // The sensible rating is measured at the heating condition, where the
    // supply-to-exhaust temperature span is largest.
    let heating_mass_flow_kg_s = flow_rate_m3_s
        * moist_air_density_kg_m3(
            SEA_LEVEL_PRESSURE_PA,
            HEATING_SUPPLY_TEMP_C,
            HEATING_SUPPLY_HUMIDITY_RATIO,
        );
    let heating_capacity_w = heating_mass_flow_kg_s
        * CP_DRY_AIR_J_KG_K
        * (HEATING_EXHAUST_TEMP_C - HEATING_SUPPLY_TEMP_C);
    let sensible = if sensible_is_adjusted {
        sensible_rating - fan_power_per_stream_w / heating_capacity_w
    } else {
        sensible_rating * (1.0 + fan_power_per_stream_w / heating_capacity_w)
    };
    if !(0.0..=1.0).contains(&sensible) {
        return Err(RecoveryDerivationError::SensibleEffectivenessOutOfRange { sensible });
    }

    let Some((total_rating, total_is_adjusted)) = total_rating else {
        return Ok(DerivedRecoveryEffectiveness {
            sensible,
            latent: 0.0,
            latent_clamped_zero: false,
        });
    };

    // The total rating is measured at the cooling condition, where the supply
    // and exhaust airstreams differ in both temperature and humidity ratio.
    let cooling_mass_flow_kg_s = flow_rate_m3_s
        * moist_air_density_kg_m3(
            SEA_LEVEL_PRESSURE_PA,
            COOLING_SUPPLY_TEMP_C,
            COOLING_SUPPLY_HUMIDITY_RATIO,
        );
    let supply_enthalpy_j_kg =
        moist_air_enthalpy(COOLING_SUPPLY_TEMP_C, COOLING_SUPPLY_HUMIDITY_RATIO);
    let exhaust_enthalpy_j_kg =
        moist_air_enthalpy(COOLING_EXHAUST_TEMP_C, COOLING_EXHAUST_HUMIDITY_RATIO);
    let enthalpy_span_j_kg = supply_enthalpy_j_kg - exhaust_enthalpy_j_kg;
    let cooling_capacity_w = cooling_mass_flow_kg_s * enthalpy_span_j_kg;
    let total_apparent = if total_is_adjusted {
        total_rating
    } else {
        total_rating * (1.0 + fan_power_per_stream_w / cooling_capacity_w)
            + fan_power_per_stream_w / cooling_capacity_w
    };
    if !(0.0..=1.0).contains(&total_apparent) {
        return Err(RecoveryDerivationError::TotalEffectivenessOutOfRange { total_apparent });
    }

    let raw_latent = if total_fan_power_w == 0.0
        && sensible == total_apparent
        && (sensible == 0.0 || sensible == 1.0)
    {
        // At these exact endpoints the outlet equals one rating inlet. Use the
        // analytical result instead of letting enthalpy round-off cross a bound.
        sensible
    } else {
        let core_outlet_temp_c =
            COOLING_SUPPLY_TEMP_C - sensible * (COOLING_SUPPLY_TEMP_C - COOLING_EXHAUST_TEMP_C);
        let outlet_temp_c = core_outlet_temp_c
            + fan_power_per_stream_w / (cooling_mass_flow_kg_s * CP_DRY_AIR_J_KG_K);
        let outlet_enthalpy_j_kg = supply_enthalpy_j_kg - total_apparent * enthalpy_span_j_kg;
        let outlet_humidity_ratio =
            humidity_ratio_from_enthalpy(outlet_temp_c, outlet_enthalpy_j_kg);
        (outlet_humidity_ratio - COOLING_SUPPLY_HUMIDITY_RATIO)
            / (COOLING_EXHAUST_HUMIDITY_RATIO - COOLING_SUPPLY_HUMIDITY_RATIO)
    };

    if raw_latent > 1.0 {
        return Err(RecoveryDerivationError::LatentEffectivenessExceedsOne { latent: raw_latent });
    }
    let (latent, latent_clamped_zero) = if raw_latent < 0.0 {
        (0.0, true)
    } else {
        (raw_latent, false)
    };

    Ok(DerivedRecoveryEffectiveness {
        sensible,
        latent,
        latent_clamped_zero,
    })
}

/// Return `value` when it is finite, otherwise a typed error naming `field`.
fn finite(value: f64, field: &'static str) -> Result<f64, RecoveryDerivationError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(RecoveryDerivationError::NonFiniteInput { field, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::CFM_TO_M3_S;
    use crate::test_utils::approx_eq;

    /// The rated airflow of the HVI/CSA C439 numeric oracle [m^3/s].
    const ORACLE_FLOW_M3_S: f64 = 110.0 * CFM_TO_M3_S;
    /// The rated total fan power of the HVI/CSA C439 numeric oracle [W].
    const ORACLE_FAN_POWER_W: f64 = 60.0;

    /// Core latent effectiveness from a core sensible effectiveness and an
    /// apparent total effectiveness with no fan power in the airstreams.
    ///
    /// Independent of the production derivation, this restates the pure
    /// enthalpy balance the zero-fan-power limit must reproduce.
    fn pure_enthalpy_latent_effectiveness(sensible: f64, total_apparent: f64) -> f64 {
        let supply_enthalpy =
            moist_air_enthalpy(COOLING_SUPPLY_TEMP_C, COOLING_SUPPLY_HUMIDITY_RATIO);
        let exhaust_enthalpy =
            moist_air_enthalpy(COOLING_EXHAUST_TEMP_C, COOLING_EXHAUST_HUMIDITY_RATIO);
        let enthalpy_span = supply_enthalpy - exhaust_enthalpy;
        let core_outlet_temp_c =
            COOLING_SUPPLY_TEMP_C - sensible * (COOLING_SUPPLY_TEMP_C - COOLING_EXHAUST_TEMP_C);
        let outlet_enthalpy = supply_enthalpy - total_apparent * enthalpy_span;
        let outlet_humidity_ratio =
            humidity_ratio_from_enthalpy(core_outlet_temp_c, outlet_enthalpy);
        (outlet_humidity_ratio - COOLING_SUPPLY_HUMIDITY_RATIO)
            / (COOLING_EXHAUST_HUMIDITY_RATIO - COOLING_SUPPLY_HUMIDITY_RATIO)
    }

    #[test]
    fn sre_tre_oracle_matches_the_hvi_c439_derivation() {
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            Some(TotalRecoveryRating::Tre(0.48)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("the oracle inputs are valid");
        approx_eq(derived.sensible, 0.734_613_418_514_561_1, 1e-12);
        approx_eq(derived.latent, 0.405_611_383_203_274_4, 1e-12);
        assert!(!derived.latent_clamped_zero);
    }

    #[test]
    fn asre_atre_oracle_matches_the_hvi_c439_derivation() {
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Asre(0.79),
            Some(TotalRecoveryRating::Atre(0.526)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("the oracle inputs are valid");
        approx_eq(derived.sensible, 0.769_703_585_396_442_8, 1e-12);
        approx_eq(derived.latent, 0.422_303_719_090_310_17, 1e-12);
        assert!(!derived.latent_clamped_zero);
    }

    #[test]
    fn hrv_without_a_total_rating_has_zero_latent_effectiveness() {
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Asre(0.79),
            None,
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("the oracle inputs are valid");
        approx_eq(derived.sensible, 0.769_703_585_396_442_8, 1e-12);
        assert_eq!(derived.latent, 0.0);
        assert!(!derived.latent_clamped_zero);
    }

    #[test]
    fn hrv_sre_sensible_matches_the_standard_derivation() {
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            None,
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("the oracle inputs are valid");
        approx_eq(derived.sensible, 0.734_613_418_514_561_1, 1e-12);
        assert_eq!(derived.latent, 0.0);
        assert!(!derived.latent_clamped_zero);
    }

    #[test]
    fn mixed_sensible_and_total_rating_forms_are_accepted() {
        let sre_atre = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            Some(TotalRecoveryRating::Atre(0.48)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("SRE with ATRE is a supported pairing");
        let asre_tre = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Asre(0.79),
            Some(TotalRecoveryRating::Tre(0.526)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("ASRE with TRE is a supported pairing");
        // The sensible axis is independent of the total axis.
        approx_eq(sre_atre.sensible, 0.734_613_418_514_561_1, 1e-12);
        approx_eq(asre_tre.sensible, 0.769_703_585_396_442_8, 1e-12);
        approx_eq(sre_atre.latent, 0.370_618_261_958_405_8, 1e-12);
        approx_eq(asre_tre.latent, 0.458_394_617_577_785_1, 1e-12);
    }

    #[test]
    fn zero_fan_power_reproduces_the_pure_enthalpy_limit() {
        let standard = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            Some(TotalRecoveryRating::Tre(0.48)),
            ORACLE_FLOW_M3_S,
            0.0,
        )
        .expect("zero fan power is valid");
        approx_eq(standard.sensible, 0.72, 1e-12);
        approx_eq(
            standard.latent,
            pure_enthalpy_latent_effectiveness(0.72, 0.48),
            1e-12,
        );

        let adjusted = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Asre(0.79),
            Some(TotalRecoveryRating::Atre(0.526)),
            ORACLE_FLOW_M3_S,
            0.0,
        )
        .expect("zero fan power is valid");
        approx_eq(adjusted.sensible, 0.79, 1e-12);
        approx_eq(
            adjusted.latent,
            pure_enthalpy_latent_effectiveness(0.79, 0.526),
            1e-12,
        );
    }

    #[test]
    fn zero_and_one_effectiveness_boundaries_are_accepted() {
        for rating in [0.0, 1.0] {
            let derived = derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(rating),
                Some(TotalRecoveryRating::Tre(rating)),
                ORACLE_FLOW_M3_S,
                0.0,
            )
            .unwrap_or_else(|err| panic!("rating {rating}: {err}"));
            approx_eq(derived.sensible, rating, 1e-12);
            approx_eq(derived.latent, rating, 1e-12);
            assert!(
                !derived.latent_clamped_zero,
                "rating {rating} was incorrectly reported as clamped"
            );
        }
    }

    #[test]
    fn zero_flow_returns_zero_effectiveness_without_dividing_by_zero() {
        for total in [
            None,
            Some(TotalRecoveryRating::Tre(0.48)),
            Some(TotalRecoveryRating::Atre(0.526)),
        ] {
            let derived = derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(0.72),
                total,
                0.0,
                ORACLE_FAN_POWER_W,
            )
            .expect("zero flow is valid");
            assert_eq!(derived.sensible, 0.0);
            assert_eq!(derived.latent, 0.0);
            assert!(!derived.latent_clamped_zero);
        }
    }

    #[test]
    fn zero_flow_still_validates_fan_power_and_ratings() {
        assert!(matches!(
            derive_hrv_erv_effectiveness(SensibleRecoveryRating::Sre(0.72), None, 0.0, -1.0,),
            Err(RecoveryDerivationError::NegativeFanPower { .. })
        ));

        let non_finite_ratings = [
            (SensibleRecoveryRating::Sre(f64::NAN), None),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Atre(f64::NAN)),
            ),
        ];
        for (sensible, total) in non_finite_ratings {
            assert!(matches!(
                derive_hrv_erv_effectiveness(sensible, total, 0.0, ORACLE_FAN_POWER_W),
                Err(RecoveryDerivationError::NonFiniteInput { .. })
            ));
        }
    }

    #[test]
    fn hvi_certified_renewaire_rows_agree_across_rating_forms() {
        // RenewAire HVI Certification Sheet (11/2025), CAN/CSA C439:
        // (model, flow [CFM], power [W], SRE, ASRE, TRE, ATRE).
        let rows: &[(&str, f64, f64, f64, f64, f64, f64)] = &[
            ("EV130", 100.0, 99.0, 0.72, 0.78, 0.56, 0.59),
            ("EV Prem+ S/SH", 51.0, 28.0, 0.74, 0.77, 0.60, 0.63),
            ("EV Prem+ M/MH", 51.0, 19.0, 0.81, 0.84, 0.77, 0.79),
            ("EV Prem L/LH", 59.0, 21.0, 0.88, 0.90, 0.76, 0.77),
            ("Aeri MT (low)", 78.0, 37.0, 0.73, 0.76, 0.56, 0.58),
            ("Aeri MT (med)", 106.0, 61.0, 0.70, 0.74, 0.50, 0.53),
            ("Aeri MT (hi)", 176.0, 145.0, 0.65, 0.70, 0.41, 0.45),
            ("Aeri MT (max)", 201.0, 194.0, 0.63, 0.69, 0.37, 0.42),
        ];

        for &(model, flow_cfm, power_w, sre, asre, tre, atre) in rows {
            let flow_m3_s = flow_cfm * CFM_TO_M3_S;
            let standard = derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(sre),
                Some(TotalRecoveryRating::Tre(tre)),
                flow_m3_s,
                power_w,
            )
            .unwrap_or_else(|err| panic!("{model} SRE/TRE: {err}"));
            let adjusted = derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Asre(asre),
                Some(TotalRecoveryRating::Atre(atre)),
                flow_m3_s,
                power_w,
            )
            .unwrap_or_else(|err| panic!("{model} ASRE/ATRE: {err}"));

            let delta_sensible = (standard.sensible - adjusted.sensible).abs();
            let delta_latent = (standard.latent - adjusted.latent).abs();
            assert!(
                delta_sensible <= 0.006,
                "{model}: sensible cross-form delta {delta_sensible} exceeds 0.006"
            );
            assert!(
                delta_latent <= 0.020,
                "{model}: latent cross-form delta {delta_latent} exceeds 0.020"
            );
        }
    }

    #[test]
    fn non_finite_inputs_fail_closed() {
        let cases: &[(
            SensibleRecoveryRating,
            Option<TotalRecoveryRating>,
            f64,
            f64,
        )] = &[
            (
                SensibleRecoveryRating::Sre(f64::NAN),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Sre(f64::INFINITY),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Asre(0.79),
                Some(TotalRecoveryRating::Atre(f64::NAN)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(f64::NEG_INFINITY)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                f64::NAN,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                f64::INFINITY,
                ORACLE_FAN_POWER_W,
            ),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                f64::NAN,
            ),
            (
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                f64::NEG_INFINITY,
            ),
        ];

        for &(sensible, total, flow_rate_m3_s, total_fan_power_w) in cases {
            let result =
                derive_hrv_erv_effectiveness(sensible, total, flow_rate_m3_s, total_fan_power_w);
            assert!(
                matches!(result, Err(RecoveryDerivationError::NonFiniteInput { .. })),
                "expected NonFiniteInput, got {result:?}"
            );
        }
    }

    #[test]
    fn negative_flow_or_fan_power_fails_closed() {
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                -ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::NegativeFlowRate { .. })
        ));
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                -ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::NegativeFanPower { .. })
        ));
    }

    #[test]
    fn out_of_range_derived_sensible_effectiveness_fails_closed() {
        // SRE = 1.0 plus the fan-power uplift exceeds one.
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(1.0),
                Some(TotalRecoveryRating::Tre(0.48)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::SensibleEffectivenessOutOfRange { .. })
        ));
        // Even a valid low ASRE drops below zero once the supply-fan uplift
        // is removed.
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Asre(0.01),
                Some(TotalRecoveryRating::Atre(0.526)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::SensibleEffectivenessOutOfRange { .. })
        ));
    }

    #[test]
    fn out_of_range_derived_total_effectiveness_fails_closed() {
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Sre(0.72),
                Some(TotalRecoveryRating::Tre(1.0)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::TotalEffectivenessOutOfRange { .. })
        ));
        assert!(matches!(
            derive_hrv_erv_effectiveness(
                SensibleRecoveryRating::Asre(0.79),
                Some(TotalRecoveryRating::Atre(-0.1)),
                ORACLE_FLOW_M3_S,
                ORACLE_FAN_POWER_W,
            ),
            Err(RecoveryDerivationError::TotalEffectivenessOutOfRange { .. })
        ));
    }

    #[test]
    fn latent_effectiveness_above_one_fails_closed() {
        // A high total effectiveness against a low sensible effectiveness
        // drives the outlet humidity ratio below the exhaust stream.
        let result = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.1),
            Some(TotalRecoveryRating::Tre(0.95)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        );
        assert!(
            matches!(
                result,
                Err(RecoveryDerivationError::LatentEffectivenessExceedsOne { .. })
            ),
            "expected LatentEffectivenessExceedsOne, got {result:?}"
        );
    }

    #[test]
    fn negative_raw_latent_effectiveness_clamps_to_zero_and_flags_it() {
        // A high sensible effectiveness against a low total effectiveness
        // drives the outlet humidity ratio above the supply stream.
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.9),
            Some(TotalRecoveryRating::Tre(0.1)),
            ORACLE_FLOW_M3_S,
            ORACLE_FAN_POWER_W,
        )
        .expect("the inputs are valid");
        assert_eq!(derived.latent, 0.0);
        assert!(derived.latent_clamped_zero);
        assert!((0.0..=1.0).contains(&derived.sensible));
    }
}
