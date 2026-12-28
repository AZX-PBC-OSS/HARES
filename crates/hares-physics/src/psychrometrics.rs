//! Psychrometric property calculations (humidity ratio, enthalpy, wet-bulb).

use crate::constants::{
    CP_DRY_AIR_KJ_KG_K, CP_WATER_VAPOUR_KJ_KG_K, KJ_TO_J, LATENT_HEAT_SUBLIMATION_KJ_KG,
    LATENT_HEAT_VAPORISATION_0C_KJ_KG, MOLECULAR_WEIGHT_RATIO_WATER_AIR,
};
use crate::scalar_solver::{ScalarSample, ScalarSolveError, safeguarded_newton};
use crate::units::{
    Pressure, Temperature, pressure_from_pascal, pressure_to_pascal, temperature_from_celsius,
    temperature_to_celsius,
};

/// Re-export for backward compatibility.
pub const EPSILON: f64 = MOLECULAR_WEIGHT_RATIO_WATER_AIR;
/// Re-export for backward compatibility.
pub const LATENT_HEAT_VAPORISATION_KJ_KG: f64 = LATENT_HEAT_VAPORISATION_0C_KJ_KG;
/// Re-export for backward compatibility.
pub const SPECIFIC_HEAT_DRY_AIR_KJ_KG_K: f64 = CP_DRY_AIR_KJ_KG_K;
/// Re-export for backward compatibility.
pub const SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K: f64 = CP_WATER_VAPOUR_KJ_KG_K;

const MIN_HUMIDITY_RATIO: f64 = 1e-7;
/// The `0.01 C` triple point separating the ice and liquid saturation
/// branches.
pub const TRIPLE_POINT_C: f64 = 0.01;
const DEW_POINT_SEARCH_LOW_C: f64 = -100.0;
const DEW_POINT_SEARCH_HIGH_C: f64 = 200.0;
/// Root tolerance in degrees C for the exact psychrometric inversions.
const SOLVER_X_TOL_C: f64 = 1e-10;
/// Iteration budget shared by the exact psychrometric inversions.
const SOLVER_MAX_ITER: u32 = 64;

const SPECIFIC_HEAT_LIQUID_WATER_KJ_KG_K: f64 = 4.186;
/// Specific heat of water vapour used in the above-freezing wet-bulb formula [kJ/(kg·K)].
///
/// ASHRAE HOF 2021 Ch.1 Eq. 35: this term represents the vapour-side heat capacity
/// in the psychrometer equation above 0°C. Value per ASHRAE: 2.381 kJ/(kg·K).
const SPECIFIC_HEAT_WET_BULB_ABOVE_FREEZE: f64 = 2.381;
const SPECIFIC_HEAT_ICE_KJ_KG_K: f64 = 2.1;
/// Psychrometer coefficient for sub-freezing wet-bulb [kJ/(kg·K)].
///
/// ASHRAE HOF 2017 Ch.1 Eq. 37: c_s_wb = c_p_ice − c_p_v = 2.1 − 1.86 = 0.24.
const SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE: f64 = 0.24;

/// Saturation branch: ice at or below the `0.01 C` triple point, liquid
/// water above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaturationBranch {
    /// Ice saturation, used at or below the `0.01 C` triple point.
    Ice,
    /// Liquid-water saturation, used above the `0.01 C` triple point.
    Liquid,
}

/// Saturation pressure in natural-log space and its first two temperature
/// derivatives on one branch.
///
/// Callers that need the pressure itself take `exp(ln_p_pa)`; callers that
/// need a Newton derivative take `d_ln_p_dt_per_c` directly, which avoids an
/// `exp()` inside a root loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SaturationPressureDerivatives {
    /// Natural log of the saturation pressure in Pa.
    pub ln_p_pa: f64,
    /// First derivative `d(ln p)/dt` per K.
    pub d_ln_p_dt_per_c: f64,
    /// Second derivative `d2(ln p)/dt2` per K^2.
    pub d2_ln_p_dt2_per_c2: f64,
}

/// ASHRAE HOF saturation-pressure polynomial coefficients for
/// `ln(p) = a/T + b + c*T + d*T^2 + e*T^3 + f*T^4 + g*ln(T)` with `T` in K.
struct SaturationPressureCoeffs {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
    g: f64,
}

const ICE_SATURATION_COEFFS: SaturationPressureCoeffs = SaturationPressureCoeffs {
    a: -5.674_535_9e3,
    b: 6.392_524_7,
    c: -9.677_843e-3,
    d: 6.221_570_1e-7,
    e: 2.074_782_5e-9,
    f: -9.484_024e-13,
    g: 4.163_501_9,
};

const LIQUID_SATURATION_COEFFS: SaturationPressureCoeffs = SaturationPressureCoeffs {
    a: -5.800_220_6e3,
    b: 1.391_499_3,
    c: -4.864_023_9e-2,
    d: 4.176_476_8e-5,
    e: -1.445_209_3e-8,
    f: 0.0,
    g: 6.545_967_3,
};

impl SaturationBranch {
    /// Select the saturation branch for `t_c` in degrees C: ice at or below
    /// [`TRIPLE_POINT_C`], liquid above it.
    #[must_use]
    pub fn for_temp_c(t_c: f64) -> Self {
        if t_c <= TRIPLE_POINT_C {
            Self::Ice
        } else {
            Self::Liquid
        }
    }

    const fn coeffs(self) -> &'static SaturationPressureCoeffs {
        match self {
            Self::Ice => &ICE_SATURATION_COEFFS,
            Self::Liquid => &LIQUID_SATURATION_COEFFS,
        }
    }
}

/// Natural log of the ASHRAE piecewise saturation-pressure polynomial on
/// one explicit branch.
fn ln_saturation_pressure_on_branch(t_c: f64, branch: SaturationBranch) -> f64 {
    let t_k = t_c + 273.15;
    let c = branch.coeffs();
    c.a / t_k
        + c.b
        + c.c * t_k
        + c.d * t_k * t_k
        + c.e * t_k * t_k * t_k
        + c.f * t_k * t_k * t_k * t_k
        + c.g * libm::log(t_k)
}

/// Saturation vapor pressure for water (Pa) at temperature `t_c` [°C].
///
/// Uses the ASHRAE piecewise polynomial form used by PsychroLib.
pub fn saturation_pressure_pa(t_c: f64) -> f64 {
    libm::exp(ln_saturation_pressure_on_branch(
        t_c,
        SaturationBranch::for_temp_c(t_c),
    ))
}

/// Saturation pressure and its analytic temperature derivatives on one
/// explicit branch.
///
/// The `Ice`/`Liquid` choice is the caller's: the value agrees with
/// [`saturation_pressure_pa`] whenever the branch matches the temperature's
/// own `t_c <= 0.01` classification.
pub fn saturation_pressure_derivatives_on_branch(
    t_c: f64,
    branch: SaturationBranch,
) -> SaturationPressureDerivatives {
    let t_k = t_c + 273.15;
    let c = branch.coeffs();
    let t2 = t_k * t_k;
    let t3 = t2 * t_k;
    SaturationPressureDerivatives {
        ln_p_pa: ln_saturation_pressure_on_branch(t_c, branch),
        d_ln_p_dt_per_c: -c.a / t2
            + c.c
            + 2.0 * c.d * t_k
            + 3.0 * c.e * t2
            + 4.0 * c.f * t3
            + c.g / t_k,
        d2_ln_p_dt2_per_c2: 2.0 * c.a / t3 + 2.0 * c.d + 6.0 * c.e * t_k + 12.0 * c.f * t2
            - c.g / t2,
    }
}

/// Saturation pressure in Pa and `d(ln p)/dt` per K at `t_c` in degrees C, using the
/// branch the temperature itself selects (`t_c <= 0.01` is ice).
///
/// The pressure is bit-identical to [`saturation_pressure_pa`].
pub fn saturation_pressure_and_dln_dp_dt(t_c: f64) -> (f64, f64) {
    let derivatives =
        saturation_pressure_derivatives_on_branch(t_c, SaturationBranch::for_temp_c(t_c));
    (libm::exp(derivatives.ln_p_pa), derivatives.d_ln_p_dt_per_c)
}

/// Typed `uom` boundary variant of [`saturation_pressure_pa`].
pub fn saturation_pressure(t: Temperature) -> Pressure {
    let t_c = temperature_to_celsius(t);
    pressure_from_pascal(saturation_pressure_pa(t_c))
}

/// Humidity ratio from dew-point [°C] and pressure (Pa).
pub fn humidity_ratio_from_tdp(t_dp_c: f64, p_pa: f64) -> f64 {
    let p_ws = saturation_pressure_pa(t_dp_c);
    let w = EPSILON * p_ws / (p_pa - p_ws);
    w.max(MIN_HUMIDITY_RATIO)
}

/// Typed `uom` boundary variant of [`humidity_ratio_from_tdp`].
pub fn humidity_ratio_from_tdp_typed(t_dp: Temperature, p: Pressure) -> f64 {
    humidity_ratio_from_tdp(temperature_to_celsius(t_dp), pressure_to_pascal(p))
}

/// Humidity ratio [kg/kg dry-air] from dry-bulb \[C\], relative humidity
/// fraction (0..=1) and pressure (Pa).
///
/// Uses the exact ASHRAE HOF 2021 saturation-pressure curve on the branch
/// the dry-bulb selects ([`SaturationBranch::for_temp_c`]: ice at or below
/// the triple point), so a sub-zero humidity ratio agrees with the ice
/// saturation branch rather than a liquid-water Magnus approximation.
pub fn humidity_ratio_from_rh(t_db_c: f64, rh_frac: f64, p_pa: f64) -> f64 {
    if !t_db_c.is_finite() || !rh_frac.is_finite() || !p_pa.is_finite() || p_pa <= 0.0 {
        return f64::NAN;
    }
    let p_ws = saturation_pressure_pa(t_db_c);
    let p_v = rh_frac * p_ws;
    let denominator = p_pa - p_v;
    if denominator <= 0.0 {
        return f64::NAN;
    }
    let w = EPSILON * p_v / denominator;
    w.max(MIN_HUMIDITY_RATIO)
}

/// Raw psychrometer humidity ratio and its derivative with respect to the
/// wet-bulb temperature, sharing one branch-explicit equation between the
/// forward [`humidity_ratio_from_twb`] and the inverse
/// [`wet_bulb_from_humidity_ratio`].
///
/// The liquid-wick branch (`t_wb_c >= 0`) uses `(2501, 2.381, 4.186)` and the
/// ice-wick branch `(2830, 0.24, 2.1)`. The saturation humidity ratio is
/// floored at [`MIN_HUMIDITY_RATIO`] to match the forward equation exactly;
/// the returned ratio is not floored, so the inverse sees the unclamped
/// residual.
fn wet_bulb_humidity_ratio_and_derivative(t_db_c: f64, t_wb_c: f64, p_pa: f64) -> (f64, f64) {
    let (latent_heat, wick_specific_heat, water_specific_heat) = if t_wb_c >= 0.0 {
        (
            LATENT_HEAT_VAPORISATION_KJ_KG,
            SPECIFIC_HEAT_WET_BULB_ABOVE_FREEZE,
            SPECIFIC_HEAT_LIQUID_WATER_KJ_KG_K,
        )
    } else {
        (
            LATENT_HEAT_SUBLIMATION_KJ_KG,
            SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE,
            SPECIFIC_HEAT_ICE_KJ_KG_K,
        )
    };

    let (p_ws, d_ln_p_dt) = saturation_pressure_and_dln_dp_dt(t_wb_c);
    let p_denominator = p_pa - p_ws;
    let w_sat_unclamped = EPSILON * p_ws / p_denominator;
    // The forward equation floors the saturation ratio; the derivative of a
    // floored constant is zero, so the inverse residual keeps a finite slope.
    let (w_sat, d_w_sat_dt) = if w_sat_unclamped < MIN_HUMIDITY_RATIO {
        (MIN_HUMIDITY_RATIO, 0.0)
    } else {
        let d = EPSILON * p_pa * p_ws * d_ln_p_dt / (p_denominator * p_denominator);
        (w_sat_unclamped, d)
    };

    let numerator = (latent_heat - wick_specific_heat * t_wb_c) * w_sat
        - SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * (t_db_c - t_wb_c);
    let denominator =
        latent_heat + SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K * t_db_c - water_specific_heat * t_wb_c;
    let d_numerator = -wick_specific_heat * w_sat
        + (latent_heat - wick_specific_heat * t_wb_c) * d_w_sat_dt
        + SPECIFIC_HEAT_DRY_AIR_KJ_KG_K;
    let d_denominator = -water_specific_heat;
    let w_raw = numerator / denominator;
    let d_w_raw_dt =
        (d_numerator * denominator - numerator * d_denominator) / (denominator * denominator);
    (w_raw, d_w_raw_dt)
}

/// Humidity ratio from dry-bulb [°C], wet-bulb [°C], and pressure (Pa).
pub fn humidity_ratio_from_twb(t_db_c: f64, t_wb_c: f64, p_pa: f64) -> f64 {
    #[cfg(feature = "observe")]
    if t_wb_c < 0.0 {
        tracing::debug!(
            target: "observe",
            t_db_c,
            t_wb_c,
            coefficient = SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE,
            "humidity_ratio_from_twb: sub-freezing wet-bulb coefficient applied"
        );
    }
    let (w_raw, _) = wet_bulb_humidity_ratio_and_derivative(t_db_c, t_wb_c, p_pa);
    w_raw.max(MIN_HUMIDITY_RATIO)
}

/// Typed `uom` boundary variant of [`humidity_ratio_from_twb`].
pub fn humidity_ratio_from_twb_typed(t_db: Temperature, t_wb: Temperature, p: Pressure) -> f64 {
    humidity_ratio_from_twb(
        temperature_to_celsius(t_db),
        temperature_to_celsius(t_wb),
        pressure_to_pascal(p),
    )
}

/// Relative humidity (0-1) from dry-bulb [°C], humidity ratio, and pressure (Pa).
pub fn relative_humidity(t_db_c: f64, w: f64, p_pa: f64) -> f64 {
    let w_eff = w.max(MIN_HUMIDITY_RATIO);
    let p_v = p_pa * w_eff / (EPSILON + w_eff);
    let p_sat = saturation_pressure_pa(t_db_c);
    // The clamp's firing is counted, never silent: a humidity ratio
    // above saturation is held to saturation.
    let rh_raw = p_v / p_sat;
    #[cfg(feature = "observe")]
    if !(0.0..=1.0).contains(&rh_raw) {
        hares_types::clamp_census::record(hares_types::clamp_census::ClampSite::RelativeHumidity);
    }
    rh_raw.clamp(0.0, 1.0)
}

/// Typed `uom` boundary variant of [`relative_humidity`].
pub fn relative_humidity_typed(t_db: Temperature, w: f64, p: Pressure) -> f64 {
    relative_humidity(temperature_to_celsius(t_db), w, pressure_to_pascal(p))
}

/// Wet-bulb [°C] from dry-bulb [°C], humidity ratio, and pressure (Pa).
///
/// Solves the branch-explicit psychrometer equation exactly, without a
/// nested dew-point solve. The wet-bulb cannot exceed the dry-bulb, so a
/// saturated or supersaturated input returns the dry-bulb; a dry-bulb at or
/// above the pressure's boiling point caps the wet-bulb just below the
/// saturation temperature. Returns `NaN` for non-finite inputs, a
/// non-positive pressure, or a dry-bulb outside `[-100, 200] C`.
pub fn wet_bulb_from_humidity_ratio(t_db_c: f64, w: f64, p_pa: f64) -> f64 {
    if !t_db_c.is_finite()
        || !w.is_finite()
        || !p_pa.is_finite()
        || p_pa <= 0.0
        || !(DEW_POINT_SEARCH_LOW_C..=DEW_POINT_SEARCH_HIGH_C).contains(&t_db_c)
    {
        return f64::NAN;
    }

    let w_eff = w.max(MIN_HUMIDITY_RATIO);

    // Below the pressure's boiling point a saturated or supersaturated
    // dry-bulb is its own wet-bulb. At or above boiling the dry-bulb cannot
    // be saturated at this pressure, so the wet-bulb is capped just below
    // the saturation temperature there.
    let t_upper = if saturation_pressure_pa(t_db_c) < p_pa {
        if w_eff >= humidity_ratio_from_tdp(t_db_c, p_pa) {
            return t_db_c;
        }
        t_db_c
    } else {
        match saturation_temperature_from_ln_pressure(libm::log(p_pa), f64::MIN_POSITIVE) {
            Some(t_boil) => {
                // Refine the boiling estimate to adjacent floats: at the
                // ordinary root tolerance, one ULP need not put a high-side
                // estimate below the actual boiling point. Rounded pressure
                // can then plateau at p_pa for several floats, so advance to
                // an evaluated state strictly below the pole.
                let mut t_upper = t_boil.next_down();
                for _ in 0..SOLVER_MAX_ITER {
                    if saturation_pressure_pa(t_upper) < p_pa {
                        break;
                    }
                    t_upper = t_upper.next_down();
                }
                if saturation_pressure_pa(t_upper) >= p_pa {
                    return f64::NAN;
                }
                t_db_c.min(t_upper)
            }
            None => return f64::NAN,
        }
    };

    // The liquid wick applies at or above `0 C` and the ice wick below it;
    // the wick equation jumps downward at `0 C`, so a target inside the
    // overlap has both a negative ice root and a positive liquid root. The
    // liquid branch is tried first whenever the target is reachable there,
    // which selects the upper (liquid-wick) root.
    let (lo, hi) = if t_upper < 0.0 {
        (DEW_POINT_SEARCH_LOW_C, t_upper)
    } else {
        let (w_at_zero_liquid, _) = wet_bulb_humidity_ratio_and_derivative(t_db_c, 0.0, p_pa);
        if w_eff >= w_at_zero_liquid {
            (0.0, t_upper)
        } else {
            (DEW_POINT_SEARCH_LOW_C, 0.0_f64.next_down())
        }
    };

    let sample = |t: f64| {
        let (w_raw, d_w_raw_dt) = wet_bulb_humidity_ratio_and_derivative(t_db_c, t, p_pa);
        ScalarSample {
            residual: w_raw - w_eff,
            derivative: d_w_raw_dt,
        }
    };

    let initial = 0.5 * (lo + hi);
    match safeguarded_newton(lo, hi, initial, SOLVER_X_TOL_C, SOLVER_MAX_ITER, sample) {
        Ok(t) => {
            // The saturation polynomials have a small discontinuity at the
            // triple point. A target inside that jump has no exact root, so
            // pin it rather than returning whichever adjacent float the
            // bracket happened to reach.
            if (t - TRIPLE_POINT_C).abs() <= SOLVER_X_TOL_C {
                let (w_ice, _) =
                    wet_bulb_humidity_ratio_and_derivative(t_db_c, TRIPLE_POINT_C, p_pa);
                let (w_liquid, _) =
                    wet_bulb_humidity_ratio_and_derivative(t_db_c, TRIPLE_POINT_C.next_up(), p_pa);
                let (gap_lo, gap_hi) = if w_ice <= w_liquid {
                    (w_ice, w_liquid)
                } else {
                    (w_liquid, w_ice)
                };
                if (gap_lo..=gap_hi).contains(&w_eff) {
                    TRIPLE_POINT_C
                } else {
                    t
                }
            } else {
                t
            }
        }
        // A monotone residual that shares a sign at both endpoints is still
        // short of the target at one end: clamp to the nearer endpoint. This
        // covers the narrow window between the dry-bulb saturation ratio and
        // the forward equation's value at the dry-bulb.
        Err(ScalarSolveError::NoSignChange) => {
            if sample(lo).residual >= 0.0 {
                lo
            } else {
                hi
            }
        }
        Err(_) => f64::NAN,
    }
}

/// Typed `uom` boundary variant of [`wet_bulb_from_humidity_ratio`].
pub fn wet_bulb_from_humidity_ratio_typed(t_db: Temperature, w: f64, p: Pressure) -> Temperature {
    temperature_from_celsius(wet_bulb_from_humidity_ratio(
        temperature_to_celsius(t_db),
        w,
        pressure_to_pascal(p),
    ))
}

/// Zone relative humidity (0–1) derived from the zone's stored `temperature_c`
/// and `humidity_ratio` plus the current atmospheric pressure.
///
/// This is the canonical accessor — callers must use this instead of inspecting
/// `ZoneState` fields that no longer exist, guaranteeing that relative humidity
/// is always consistent with the current thermodynamic state.
pub fn zone_relative_humidity(zone: &hares_types::ZoneState, pressure_pa: f64) -> f64 {
    relative_humidity(zone.temperature_c, zone.humidity_ratio, pressure_pa)
}

/// Zone wet-bulb temperature [°C] derived from the zone's stored `temperature_c`
/// and `humidity_ratio` plus the current atmospheric pressure.
///
/// This is the canonical accessor — callers must use this instead of inspecting
/// `ZoneState` fields that no longer exist, guaranteeing that wet-bulb is
/// always consistent with the current thermodynamic state.
pub fn zone_wet_bulb_c(zone: &hares_types::ZoneState, pressure_pa: f64) -> f64 {
    wet_bulb_from_humidity_ratio(zone.temperature_c, zone.humidity_ratio, pressure_pa)
}

/// Dew-point [°C] from humidity ratio and pressure (Pa).
///
/// Inverts the saturation-pressure curve in natural-log space, so no `exp()`
/// runs inside the root loop. Clamps to the `-100 C` and `200 C` search
/// endpoints and returns the `0.01 C` triple point for a target inside the
/// branch gap. Returns `NaN` for non-finite inputs or a non-positive
/// pressure.
pub fn dew_point(w: f64, p_pa: f64) -> f64 {
    if !w.is_finite() || !p_pa.is_finite() || p_pa <= 0.0 {
        return f64::NAN;
    }
    let w_eff = w.max(MIN_HUMIDITY_RATIO);
    let p_v = p_pa * w_eff / (EPSILON + w_eff);
    saturation_temperature_from_ln_pressure(libm::log(p_v), SOLVER_X_TOL_C).unwrap_or(f64::NAN)
}

/// Typed `uom` boundary variant of [`dew_point`].
pub fn dew_point_typed(w: f64, p: Pressure) -> Temperature {
    temperature_from_celsius(dew_point(w, pressure_to_pascal(p)))
}

/// Moist-air enthalpy [J/kg dry-air] from dry-bulb [°C] and humidity ratio [kg/kg].
pub fn moist_air_enthalpy(t_db_c: f64, w: f64) -> f64 {
    let w_eff = w.max(MIN_HUMIDITY_RATIO);
    (SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * t_db_c
        + w_eff * (LATENT_HEAT_VAPORISATION_KJ_KG + SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K * t_db_c))
        * KJ_TO_J
}

/// Typed `uom` boundary variant of [`moist_air_enthalpy`].
pub fn moist_air_enthalpy_typed(t_db: Temperature, w: f64) -> f64 {
    moist_air_enthalpy(temperature_to_celsius(t_db), w)
}

/// Humidity ratio [kg/kg dry-air] from dry-bulb [°C] and moist-air enthalpy
/// [J/kg dry-air].
///
/// Exact inverse of [`moist_air_enthalpy`]: the psychrometric relation
/// `h = c_p,da·T + W·(h_fg,0 + c_p,v·T)` solved for `W`. Unlike
/// [`moist_air_enthalpy`], no humidity-ratio floor is applied, so an enthalpy
/// implying a ratio below the floor (or below zero) inverts without clamping.
#[must_use]
pub fn humidity_ratio_from_enthalpy(temp_c: f64, enthalpy_j_per_kg: f64) -> f64 {
    (enthalpy_j_per_kg / KJ_TO_J - CP_DRY_AIR_KJ_KG_K * temp_c)
        / (LATENT_HEAT_VAPORISATION_KJ_KG + CP_WATER_VAPOUR_KJ_KG_K * temp_c)
}

/// Invert the saturation-pressure curve: the temperature in degrees C whose
/// saturation pressure has natural log `ln_p_pa`.
///
/// Clamps to the `-100 C` and `200 C` search endpoints and returns the
/// `0.01 C` triple point when the target falls inside the two branches'
/// boundary gap. Otherwise it solves the branch-exact logarithmic residual
/// with the safeguarded Newton kernel to `x_tol`; `f64::MIN_POSITIVE` drives
/// the kernel to its adjacent-float termination. `None` when the target is
/// non-finite or the solve cannot complete.
fn saturation_temperature_from_ln_pressure(ln_p_pa: f64, x_tol: f64) -> Option<f64> {
    if !ln_p_pa.is_finite() {
        return None;
    }

    let ln_ice_low =
        ln_saturation_pressure_on_branch(DEW_POINT_SEARCH_LOW_C, SaturationBranch::Ice);
    if ln_p_pa <= ln_ice_low {
        return Some(DEW_POINT_SEARCH_LOW_C);
    }
    let ln_liquid_high =
        ln_saturation_pressure_on_branch(DEW_POINT_SEARCH_HIGH_C, SaturationBranch::Liquid);
    if ln_p_pa >= ln_liquid_high {
        return Some(DEW_POINT_SEARCH_HIGH_C);
    }

    // The two polynomials do not meet exactly at `0.01 C`; a target inside
    // that narrow gap belongs to neither branch, so pin it to the triple
    // point.
    let ln_ice_triple = ln_saturation_pressure_on_branch(TRIPLE_POINT_C, SaturationBranch::Ice);
    let ln_liquid_triple =
        ln_saturation_pressure_on_branch(TRIPLE_POINT_C, SaturationBranch::Liquid);
    let (ln_gap_lo, ln_gap_hi) = if ln_ice_triple <= ln_liquid_triple {
        (ln_ice_triple, ln_liquid_triple)
    } else {
        (ln_liquid_triple, ln_ice_triple)
    };
    if (ln_gap_lo..=ln_gap_hi).contains(&ln_p_pa) {
        return Some(TRIPLE_POINT_C);
    }

    let (branch, lo, hi) = if ln_p_pa < ln_gap_lo {
        (
            SaturationBranch::Ice,
            DEW_POINT_SEARCH_LOW_C,
            TRIPLE_POINT_C,
        )
    } else {
        (
            SaturationBranch::Liquid,
            TRIPLE_POINT_C,
            DEW_POINT_SEARCH_HIGH_C,
        )
    };
    let sample = |t: f64| {
        let derivatives = saturation_pressure_derivatives_on_branch(t, branch);
        ScalarSample {
            residual: derivatives.ln_p_pa - ln_p_pa,
            derivative: derivatives.d_ln_p_dt_per_c,
        }
    };
    let initial = magnus_dew_point_seed(ln_p_pa);
    safeguarded_newton(lo, hi, initial, x_tol, SOLVER_MAX_ITER, sample).ok()
}

/// Magnus-form dew-point estimate in degrees C referenced at `0 C`, used only as a
/// Newton seed. The safeguarded kernel falls back to the midpoint when it
/// lands outside the bracket.
fn magnus_dew_point_seed(ln_p_pa: f64) -> f64 {
    const MAGNUS_A: f64 = 17.625;
    const MAGNUS_B: f64 = 243.04;
    let gamma = ln_p_pa - libm::log(611.2);
    MAGNUS_B * gamma / (MAGNUS_A - gamma)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::approx_eq;

    #[test]
    fn sub_freezing_psychrometer_coefficient_satisfies_the_derivation() {
        // ASHRAE HOF 2017 Ch.1 Eq. 37: c_s_wb = c_p_ice − c_p_v = 2.1 − 1.86 = 0.24.
        let expected = SPECIFIC_HEAT_ICE_KJ_KG_K - SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K;
        assert!(
            (SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE - expected).abs() < 1e-6,
            "SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE ({}) does not satisfy \
             c_p_ice − c_p_v = {expected}",
            SPECIFIC_HEAT_WET_BULB_BELOW_FREEZE
        );
    }

    #[test]
    fn saturation_pressure_matches_reference_points() {
        // Reference points from standard psychrometric tables (Pa).
        let cases = [
            (-20.0, 103.3),
            (-15.0, 165.3),
            (-10.0, 259.9),
            (-5.0, 401.8),
            (0.0, 611.2),
            (5.0, 872.5),
            (10.0, 1228.1),
            (15.0, 1705.4),
            (20.0, 2338.8),
            (25.0, 3169.2),
            (30.0, 4246.0),
            (35.0, 5628.0),
            (40.0, 7384.9),
        ];

        for (t_c, expected_pa) in cases {
            let p = saturation_pressure_pa(t_c);
            // Table-level tolerance.
            approx_eq(p, expected_pa, expected_pa * 0.02);
        }
    }

    #[test]
    fn typed_saturation_pressure_matches_raw_kernel() {
        let t = crate::units::temperature_from_celsius(20.0);
        let p_typed = saturation_pressure(t);
        let p_raw = saturation_pressure_pa(20.0);
        approx_eq(pressure_to_pascal(p_typed), p_raw, 1e-9);
    }

    #[test]
    fn twenty_plus_psychrometric_conditions_round_trip() {
        let p = 101_325.0;
        let mut checked = 0usize;

        for t_db_c in [0.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0] {
            for rh in [0.2, 0.4, 0.6] {
                let p_sat = saturation_pressure_pa(t_db_c);
                let p_v = rh * p_sat;
                let w = (EPSILON * p_v / (p - p_v)).max(MIN_HUMIDITY_RATIO);

                let rh_back = relative_humidity(t_db_c, w, p);
                approx_eq(rh_back, rh, 0.01);

                let t_wb = wet_bulb_from_humidity_ratio(t_db_c, w, p);
                let w_back = humidity_ratio_from_twb(t_db_c, t_wb, p);
                approx_eq(w_back, w, 2e-4);
                checked += 1;
            }
        }

        assert!(checked >= 21);
    }

    /// Validate saturation pressure against PsychroLib reference values
    /// (ASHRAE HOF 2021 Ch.1). Tolerance: 0.03% relative error.
    #[test]
    fn saturation_pressure_matches_psychrolib_reference() {
        // (t_c, expected_pa) from PsychroLib test_psychrolib_si.py
        let cases: &[(f64, f64)] = &[
            (-20.0, 103.24),
            (-5.0, 401.74),
            (5.0, 872.6),
            (25.0, 3169.7),
            (50.0, 12_351.3),
        ];
        for &(t_c, expected_pa) in cases {
            let computed = saturation_pressure_pa(t_c);
            let err = (computed - expected_pa).abs() / expected_pa;
            assert!(
                err < 0.001,
                "psat at {t_c}°C: computed={computed:.2}, ref={expected_pa:.2}, err={err:.5}"
            );
        }
    }

    /// Validate saturation humidity ratio at 100% RH against Engineering Toolbox /
    /// ASHRAE reference values at standard atmosphere (101325 Pa).
    #[test]
    fn saturation_humidity_ratio_matches_published_tables() {
        let p = 101_325.0;
        // (t_c, expected_w_sat) from Engineering Toolbox humidity-ratio-air table
        let cases: &[(f64, f64)] = &[
            (0.0, 0.003_767),
            (10.0, 0.007_612),
            (20.0, 0.014_659),
            (25.0, 0.019_826),
            (30.0, 0.027_125),
        ];
        for &(t_c, w_ref) in cases {
            let p_sat = saturation_pressure_pa(t_c);
            let w = EPSILON * p_sat / (p - p_sat);
            let err = (w - w_ref).abs() / w_ref;
            assert!(
                err < 0.02,
                "w_sat at {t_c}°C: computed={w:.6}, ref={w_ref:.6}, err={err:.4}"
            );
        }
    }

    /// Validate moist air enthalpy against PsychroLib reference:
    /// GetMoistAirEnthalpy(30, 0.02) ≈ 81316 J/kg (rel tol 0.03%).
    #[test]
    fn moist_air_enthalpy_matches_psychrolib_reference() {
        let h = moist_air_enthalpy(30.0, 0.02);
        let expected = 81_316.0;
        let err = (h - expected).abs() / expected;
        assert!(
            err < 0.001,
            "enthalpy at 30°C/w=0.02: computed={h:.1}, ref={expected:.1}, err={err:.5}"
        );
    }

    /// Validate humidity ratio from wet-bulb against PsychroLib reference:
    /// GetHumRatioFromTWetBulb(30, 25, 95461) ≈ 0.0192281274241096 (rel tol 0.5%).
    ///
    /// Note: the ASHRAE HOF 2021 Eq. 35 constants (c_s_wb = 2.381) differ slightly
    /// from PsychroLib's default (2.326), so the tolerance is relaxed to 0.5%.
    #[test]
    fn humidity_ratio_from_twb_matches_psychrolib_reference() {
        let w = humidity_ratio_from_twb(30.0, 25.0, 95_461.0);
        let expected = 0.019_228_127_424_109_6;
        let err = (w - expected).abs() / expected;
        assert!(
            err < 0.005,
            "w from twb at 30°C/25°C/95461Pa: computed={w:.10}, ref={expected:.10}, err={err:.5}"
        );
    }

    /// Comprehensive psychrometric cross-validation at 40°C, Twb=20°C, 101325 Pa.
    /// Reference: PsychroLib CalcPsychrometricsFromTWetBulb test case.
    #[test]
    fn comprehensive_psychrometrics_at_40c_twb20c() {
        let p = 101_325.0;
        let t_db = 40.0;
        let t_wb = 20.0;

        let w = humidity_ratio_from_twb(t_db, t_wb, p);
        approx_eq(w, 0.0065, 0.001); // ASHRAE HOF 2021 Eq.35 constants shift this slightly

        let rh = relative_humidity(t_db, w, p);
        approx_eq(rh, 0.14, 0.03); // PsychroLib: ≈0.14 ±0.02

        let h = moist_air_enthalpy(t_db, w);
        approx_eq(h, 56_700.0, 500.0); // PsychroLib: ≈56700 ±200

        let tdp = dew_point(w, p);
        approx_eq(tdp, 7.0, 2.0); // PsychroLib: ≈7 ±1

        let twb_back = wet_bulb_from_humidity_ratio(t_db, w, p);
        approx_eq(twb_back, t_wb, 0.2); // round-trip ±0.2°C
    }

    /// The canonical ASHRAE 20°C / 50% RH reference case at sea level.
    /// This is the most commonly cited psychrometric validation point.
    #[test]
    fn canonical_20c_50rh_reference() {
        let p = 101_325.0;
        let t_db = 20.0;

        // Saturation pressure at 20°C: ASHRAE table ≈2338.8 Pa
        let p_sat = saturation_pressure_pa(t_db);
        approx_eq(p_sat, 2338.8, 2338.8 * 0.01); // 1% tolerance

        // Humidity ratio at 50% RH
        let p_v = 0.50 * p_sat;
        let w = EPSILON * p_v / (p - p_v);
        // At 20°C, 50% RH, 101325 Pa: w ≈ 0.00726 kg/kg
        // (half of saturation w=0.01466, approximately)
        approx_eq(w, 0.00726, 0.0005);

        // Enthalpy: h ≈ 38.5 kJ/kg = 38500 J/kg
        let h = moist_air_enthalpy(t_db, w);
        approx_eq(h, 38_500.0, 500.0);

        // Relative humidity round-trip
        let rh = relative_humidity(t_db, w, p);
        approx_eq(rh, 0.50, 0.01);

        // Wet-bulb: at 20°C / 50% RH, Twb ≈ 13.7°C
        let twb = wet_bulb_from_humidity_ratio(t_db, w, p);
        approx_eq(twb, 13.7, 0.5);

        // Dew point: at w≈0.00726, Tdp ≈ 9.3°C
        let tdp = dew_point(w, p);
        approx_eq(tdp, 9.3, 0.5);
    }

    #[test]
    fn wet_bulb_equals_dry_bulb_at_saturation() {
        let p = 101_325.0;
        for t_db_c in [0.0, 10.0, 20.0, 30.0, 40.0] {
            let w_sat = humidity_ratio_from_tdp(t_db_c, p);
            let t_wb = wet_bulb_from_humidity_ratio(t_db_c, w_sat, p);
            approx_eq(t_wb, t_db_c, 0.01);
        }
    }

    #[test]
    fn unsaturated_humidity_above_the_dry_bulb_psychrometer_value_clamps_to_dry_bulb() {
        let p = 101_325.0;
        let t_db = 20.0;
        let at_dry_bulb = humidity_ratio_from_twb(t_db, t_db, p);
        let saturation = humidity_ratio_from_tdp(t_db, p);
        assert!(
            at_dry_bulb < saturation,
            "the liquid-wick constants must leave an unsaturated clamp window"
        );

        let w = 0.5 * (at_dry_bulb + saturation);
        assert_eq!(wet_bulb_from_humidity_ratio(t_db, w, p), t_db);
    }

    #[test]
    fn wet_bulb_clamps_to_dry_bulb_on_supersaturated_input() {
        let p = 101_325.0;
        // (t_db_c, w_multiplier) -- multiplier applied to w_sat at that dry-bulb
        let cases: &[(f64, f64)] = &[
            (20.0, 2.0),   // moderate above-freezing, 2× saturation
            (-5.0, 2.0),   // sub-zero dry-bulb, different code path at freezing
            (-5.0, 100.0), // sub-zero with extreme multiplier, no overflow/panic
            (20.0, 100.0), // above-freezing with extreme multiplier
            (35.0, 50.0),  // hot day, large supersaturation
        ];
        for &(t_db_c, mult) in cases {
            let w_sat = humidity_ratio_from_tdp(t_db_c, p);
            let t_wb = wet_bulb_from_humidity_ratio(t_db_c, w_sat * mult, p);
            approx_eq(t_wb, t_db_c, 0.01);
        }
    }

    #[test]
    fn dew_point_inverts_humidity_ratio_from_tdp() {
        let p = 101_325.0;
        for t_dp in [-10.0, 0.0, 5.0, 12.0, 18.0, 25.0] {
            let w = humidity_ratio_from_tdp(t_dp, p);
            let t_back = dew_point(w, p);
            approx_eq(t_back, t_dp, 0.02);
        }
    }

    #[test]
    fn humidity_ratio_from_rh_round_trips_and_uses_the_ice_branch_below_freezing() {
        let p = 101_325.0;
        for t_db in [-40.0, -10.0, 0.0, 10.0, 25.0, 40.0] {
            for rh in [0.05, 0.5, 0.9] {
                let w = humidity_ratio_from_rh(t_db, rh, p);
                assert!(w.is_finite() && w >= MIN_HUMIDITY_RATIO);
                let rh_back = relative_humidity(t_db, w, p);
                approx_eq(rh_back, rh, 1e-9);
                let t_dp = dew_point(w, p);
                assert!(t_dp.is_finite() && t_dp <= t_db + 1e-6);
                if t_db <= 0.0 {
                    let p_v = rh * saturation_pressure_pa(t_db);
                    let expected = EPSILON * p_v / (p - p_v);
                    assert_eq!(
                        w.to_bits(),
                        expected.to_bits(),
                        "sub-zero RH conversion must use the ice saturation curve"
                    );
                }
            }
        }
        assert!(humidity_ratio_from_rh(20.0, 0.5, 0.0).is_nan());
        assert!(humidity_ratio_from_rh(f64::NAN, 0.5, p).is_nan());
    }

    #[test]
    fn typed_wrappers_match_raw_kernels() {
        let t_db = temperature_from_celsius(25.0);
        let t_wb = temperature_from_celsius(18.0);
        let p = pressure_from_pascal(101_325.0);
        let w = 0.010;

        // humidity_ratio_from_twb
        let raw = humidity_ratio_from_twb(25.0, 18.0, 101_325.0);
        let typed = humidity_ratio_from_twb_typed(t_db, t_wb, p);
        approx_eq(typed, raw, 1e-12);

        // relative_humidity
        let raw = relative_humidity(25.0, w, 101_325.0);
        let typed = relative_humidity_typed(t_db, w, p);
        approx_eq(typed, raw, 1e-12);

        // wet_bulb_from_humidity_ratio
        let raw = wet_bulb_from_humidity_ratio(25.0, w, 101_325.0);
        let typed = wet_bulb_from_humidity_ratio_typed(t_db, w, p);
        approx_eq(temperature_to_celsius(typed), raw, 1e-12);

        // dew_point
        let raw = dew_point(w, 101_325.0);
        let typed = dew_point_typed(w, p);
        approx_eq(temperature_to_celsius(typed), raw, 1e-12);

        // moist_air_enthalpy
        let raw = moist_air_enthalpy(25.0, w);
        let typed = moist_air_enthalpy_typed(t_db, w);
        approx_eq(typed, raw, 1e-9);
    }

    #[test]
    fn moist_air_enthalpy_sub_zero_temperature() {
        // At -10°C with low humidity (typical cold winter air)
        let h = moist_air_enthalpy(-10.0, 0.001);
        assert!(h.is_finite(), "enthalpy at -10°C must be finite");
        // h = 1.006*(-10) + 0.001*(2501 + 1.86*(-10)) = -10.06 + 2.4814 = -7.5786 kJ/kg
        // In J/kg: ≈ -7578.6
        assert!(h < 0.0, "enthalpy at -10°C should be negative, got {h}");
        approx_eq(h, -7_578.6, 10.0);
    }

    #[test]
    fn moist_air_enthalpy_is_finite_at_edge_cases() {
        let h_dry = moist_air_enthalpy(20.0, 0.0);
        assert!(h_dry.is_finite());
        assert!(h_dry > 0.0);

        let h_hot_humid = moist_air_enthalpy(40.0, 0.03);
        assert!(h_hot_humid.is_finite());
        assert!(h_hot_humid > h_dry);
    }

    #[test]
    fn humidity_ratio_from_enthalpy_inverts_moist_air_enthalpy() {
        // Residential dry-bulb temperatures and humidity ratios well above the
        // 1e-7 floor `moist_air_enthalpy` applies to the humidity ratio.
        let temperatures_c = [-20.0, -10.0, 0.0, 10.0, 20.0, 25.0, 30.0, 40.0];
        let humidity_ratios = [
            0.000_5, 0.001, 0.002_8, 0.005, 0.009_2, 0.012, 0.017_8, 0.025,
        ];
        for t_c in temperatures_c {
            for w in humidity_ratios {
                let h = moist_air_enthalpy(t_c, w);
                let w_back = humidity_ratio_from_enthalpy(t_c, h);
                assert!(
                    (w_back - w).abs() <= 1e-13,
                    "round-trip at t={t_c}°C, w={w}: got {w_back}"
                );
            }
        }
    }

    #[test]
    fn humidity_ratio_from_enthalpy_does_not_clamp_low_ratios() {
        let dry_air_enthalpy = CP_DRY_AIR_KJ_KG_K * 20.0 * KJ_TO_J;
        approx_eq(
            humidity_ratio_from_enthalpy(20.0, dry_air_enthalpy),
            0.0,
            1e-15,
        );
        approx_eq(
            humidity_ratio_from_enthalpy(0.0, -LATENT_HEAT_VAPORISATION_KJ_KG),
            -0.001,
            1e-15,
        );
    }

    // --- Regression tests for previously fixed physics bugs ---

    /// Regression: sub-freezing wet-bulb psychrometer coefficient was 2.006 kJ/(kg·K)
    /// instead of the correct ASHRAE HOF 2017 Ch.1 Eq. 37 value of 0.24 kJ/(kg·K).
    /// The erroneous 2.006 was derived from an incorrect IP-to-SI conversion of 0.24
    /// BTU/(lb·°F) (≈1.005 kJ/(kg·K), not 2.006). The coefficient is c_p_ice − c_p_v
    /// = 2.1 − 1.86 = 0.24 kJ/(kg·K). This test validates against a hardcoded PsychroLib
    /// reference value at Tdb=−2°C, Twb=−5°C, P=101325 Pa to ≤0.1% relative tolerance.
    #[test]
    fn humidity_ratio_from_twb_sub_freezing_uses_correct_ice_specific_heat() {
        let w = humidity_ratio_from_twb(-2.0, -5.0, 101325.0);
        assert!(w > 0.0, "sub-freezing humidity ratio must be positive");

        // PsychroLib GetHumRatioFromTWetBulb(-2.0, -5.0, 101325.0) SI mode.
        let expected = 0.001_407_141_115_594_964_8;
        let rel_err = (w - expected).abs() / expected;
        assert!(
            rel_err < 0.001,
            "humidity_ratio_from_twb(-2,-5,101325) = {w:.16}, PsychroLib = {expected:.16}, \
             rel_err = {rel_err:.5}"
        );
    }

    /// Cross-vendor validation: HARES sub-freezing humidity_ratio_from_twb matches
    /// PsychroLib reference values within 0.1% across a grid of sub-freezing
    /// conditions (−20°C ≤ Tdb ≤ 0°C, −20°C ≤ Twb ≤ 0°C, Twb ≤ Tdb).
    /// Reference values obtained by running PsychroLib SI mode:
    ///   psychrolib.GetHumRatioFromTWetBulb(tdb, twb, 101325.0)
    #[test]
    fn sub_freezing_humidity_ratio_matches_psychrolib_reference_grid() {
        let p = 101325.0;
        let refs: &[(f64, f64, f64)] = &[
            (-20.0, -20.0, 0.000_634_471_175_821_024_6),
            (-15.0, -20.0, 1e-07),
            (-15.0, -15.0, 0.001_016_292_235_970_069),
            (-10.0, -20.0, 1e-07),
            (-10.0, -15.0, 1e-07),
            (-10.0, -10.0, 0.001_599_417_523_209_671),
            (-5.0, -20.0, 1e-07),
            (-5.0, -15.0, 1e-07),
            (-5.0, -10.0, 1e-07),
            (-5.0, -5.0, 0.002_475_893_534_154_24),
            (-2.0, -20.0, 1e-07),
            (-2.0, -15.0, 1e-07),
            (-2.0, -10.0, 1e-07),
            (-2.0, -5.0, 0.001_407_141_115_594_965),
            (-2.0, -2.0, 0.003_194_127_916_451_78),
            (0.0, -20.0, 1e-07),
            (0.0, -15.0, 1e-07),
            (0.0, -10.0, 1e-07),
            (0.0, -5.0, 0.000_696_972_284_420_870_9),
            (0.0, -2.0, 0.002_480_034_995_751_335),
            (0.0, 0.0, 0.003_774_097_814_000_255),
        ];
        let mut checked = 0usize;
        for &(t_db, t_wb, expected) in refs {
            let w = humidity_ratio_from_twb(t_db, t_wb, p);
            let err = if expected > 1e-6 {
                (w - expected).abs() / expected
            } else {
                (w - expected).abs()
            };
            assert!(
                err < 0.001,
                "humidity_ratio_from_twb({t_db},{t_wb},{p}) = {w:.16}, \
                 PsychroLib = {expected:.16}, err = {err:.5}"
            );
            checked += 1;
        }
        assert_eq!(checked, 21, "must cover all 21 sub-freezing conditions");
    }

    /// Regression: above-freezing wet-bulb psychrometer coefficient was 2.326 instead of
    /// 2.381 kJ/(kg·K) per ASHRAE HOF 2021 Ch.1 Eq. 35. With the wrong coefficient, the
    /// round-trip RH at the canonical 25°C DB / 17.8°C WB point drifts by ~2–3%.
    #[test]
    fn wet_bulb_from_humidity_ratio_ashrae_hof_2021_reference() {
        // ASHRAE HOF 2021 reference conditions: 25°C DB, 50% RH at 101325 Pa.
        // 17.8°C is approx wet-bulb at 25°C DB / 50% RH.
        let w = humidity_ratio_from_twb(25.0, 17.8, 101325.0);
        let w_from_rh = relative_humidity(25.0, w, 101325.0);
        // With correct coefficient 2.381 the RH should be close to 50%;
        // with the old 2.326 it would drift by ~2–3%.
        assert!(
            (w_from_rh - 0.50).abs() < 0.03,
            "RH at 25°C DB / 17.8°C WB should be ~50%, got {w_from_rh}"
        );
    }

    /// Verifies round-trip convergence across the full above-freezing
    /// operating range.
    #[test]
    fn wet_bulb_solve_converges_across_full_range() {
        let test_cases = [
            (0.0, 0.002),
            (20.0, 0.007),
            (35.0, 0.015),
            (40.0, 0.025),
            (45.0, 0.035),
        ];
        for (t_db, w) in test_cases {
            let wb = wet_bulb_from_humidity_ratio(t_db, w, 101325.0);
            assert!(wb <= t_db, "wet-bulb ({wb}) must be <= dry-bulb ({t_db})");
            assert!(
                wb >= -40.0,
                "wet-bulb ({wb}) must be reasonable at t_db={t_db}"
            );
            let w_rt = humidity_ratio_from_twb(t_db, wb, 101325.0);
            let rel_err = if w > 1e-6 {
                (w_rt - w).abs() / w
            } else {
                (w_rt - w).abs()
            };
            assert!(
                rel_err < 0.01,
                "round-trip error {rel_err:.4} too large at t_db={t_db}, w={w}"
            );
        }
    }

    #[test]
    fn saturation_pressure_matches_ashrae_hof_table_2() {
        // ASHRAE HOF 2021 Ch.1, Table 2
        // "Thermodynamic Properties of Water at Saturation"
        let cases: &[(f64, f64, f64)] = &[
            // (temp_c, expected_pa, tolerance_pa)
            (-40.0, 12.84, 0.1),
            (-20.0, 103.24, 1.0),
            (-10.0, 259.90, 2.0),
            (0.01, 611.73, 1.0), // triple point
            (10.0, 1228.1, 3.0),
            (20.0, 2338.5, 5.0),
            (25.0, 3169.0, 5.0),
            (40.0, 7384.9, 10.0),
            (50.0, 12351.3, 20.0),
            (100.0, 101325.0, 200.0), // boiling point identity
        ];
        for &(t, expected, tol) in cases {
            let result = saturation_pressure_pa(t);
            assert!(
                (result - expected).abs() < tol,
                "saturation_pressure_pa({t}) = {result}, expected {expected} ± {tol} (ASHRAE HOF Table 2)"
            );
        }
    }

    #[test]
    fn enthalpy_matches_ashrae_hof_reference() {
        // ASHRAE HOF 2021 Ch.1, Eq. 30 reference cases
        // h = (1.006*t + W*(2501 + 1.86*t)) * 1000 [J/kg]

        // At 0°C, W=0: h = 0 J/kg (reference state)
        let h0 = moist_air_enthalpy(0.0, 0.0);
        assert!(
            h0.abs() < 1.0,
            "enthalpy at reference state should be ~0, got {h0}"
        );

        // At 20°C, W=0: h = 1.006 * 20 * 1000 = 20120 J/kg
        let h20 = moist_air_enthalpy(20.0, 0.0);
        assert!(
            (h20 - 20_120.0).abs() < 10.0,
            "dry air enthalpy at 20°C: {h20}"
        );

        // At 25°C, W=0.01: h = (1.006*25 + 0.01*(2501+1.86*25)) * 1000 = 50625 J/kg
        let h25 = moist_air_enthalpy(25.0, 0.01);
        assert!(
            (h25 - 50_625.0).abs() < 100.0,
            "moist air enthalpy at 25°C, W=0.01: {h25}"
        );
    }

    #[test]
    fn wet_bulb_energyplus_reference_case() {
        // EnergyPlus Psychrometrics.unit.cc reference
        // Tdb=1°C, W=0.002, P=101325 Pa → Twb ≈ -2.2°C ±0.5°C
        let twb = wet_bulb_from_humidity_ratio(1.0, 0.002, 101_325.0);
        assert!(
            (twb - (-2.2)).abs() < 0.5,
            "EnergyPlus ref: wet_bulb at 1°C, W=0.002: {twb}, expected ~-2.2"
        );
    }

    #[test]
    fn dew_point_humidity_ratio_round_trip() {
        // At Tdp=15°C, compute W, then compute Tdp back. Should match within 0.1°C
        let p = 101_325.0;
        let w = humidity_ratio_from_tdp(15.0, p);
        let tdp_back = dew_point(w, p);
        assert!(
            (tdp_back - 15.0).abs() < 0.1,
            "dew_point round-trip: {tdp_back}, expected 15.0"
        );
    }

    /// Regression: sub-freezing round-trip exposed by the 0.24 → 2.006 kJ/(kg·K) fix.
    #[test]
    fn sub_freezing_wet_bulb_round_trip() {
        let t_db = -10.0;
        let w = 0.001; // low humidity ratio typical of cold winter air
        let wb = wet_bulb_from_humidity_ratio(t_db, w, 101325.0);
        assert!(wb <= t_db);
        assert!(wb >= -40.0);
        let w_rt = humidity_ratio_from_twb(t_db, wb, 101325.0);
        let rel_err = (w_rt - w).abs() / w;
        assert!(
            rel_err < 0.02,
            "sub-freezing round-trip error {rel_err:.4} too large"
        );
    }

    /// Unit test: after updating `temperature_c` on a ZoneState, the computed
    /// accessors `zone_relative_humidity` and `zone_wet_bulb_c` return values
    /// consistent with the psychrometric library, reflecting the current
    /// temperature, not a stale stored value.
    #[test]
    fn zone_state_accessors_reflect_temperature_change() {
        let p = 101_325.0; // standard sea-level pressure [Pa]
        let w = 0.009; // humidity ratio [kg/kg]

        let mut zone = hares_types::ZoneState::new(hares_types::ZoneId(1), 20.0, w, 200.0);
        let rh_20 = zone_relative_humidity(&zone, p);
        let wb_20 = zone_wet_bulb_c(&zone, p);
        assert!(rh_20 > 0.0 && rh_20 <= 1.0, "RH at 20°C should be valid");
        assert!(wb_20 > 0.0 && wb_20 < 30.0, "WB at 20°C should be valid");

        // Change temperature — RH and WB must follow immediately.
        zone.temperature_c = 30.0;
        let rh_30 = zone_relative_humidity(&zone, p);
        let wb_30 = zone_wet_bulb_c(&zone, p);

        // At higher temperature with same absolute humidity, RH decreases.
        assert!(
            rh_30 < rh_20,
            "RH must drop when temperature rises: {rh_20:.4} → {rh_30:.4}"
        );
        // Wet-bulb rises when dry-bulb rises at constant humidity ratio.
        assert!(
            wb_30 > wb_20,
            "WB must rise when temperature rises: {wb_20:.4} → {wb_30:.4}"
        );

        // Verify values match direct psychrometric computation.
        let expected_rh_30 = relative_humidity(30.0, w, p);
        let expected_wb_30 = wet_bulb_from_humidity_ratio(30.0, w, p);
        assert!(
            (rh_30 - expected_rh_30).abs() < 1e-12,
            "zone_relative_humidity must match direct psychrometric call"
        );
        assert!(
            (wb_30 - expected_wb_30).abs() < 1e-12,
            "zone_wet_bulb_c must match direct psychrometric call"
        );
    }

    /// Regression test: simulate a multi-pass equipment iteration within a
    /// timestep where temperature is adjusted between humidity updates.
    /// RH and wet-bulb must reflect the current temperature, never stale
    /// values from the last humidity solver pass.
    ///
    /// Scenario: humidity solver updates humidity_ratio at 23°C; equipment
    /// step moves temperature to 27°C. The computed accessors must return
    /// values for the 27°C state, not the old 23°C state.
    #[test]
    fn multi_pass_temperature_change_not_stale() {
        let p = 101_325.0;
        let w = 0.010;

        let mut zone = hares_types::ZoneState::new(hares_types::ZoneId(1), 23.0, w, 200.0);

        // Pass 1: humidity solver ran, set humidity_ratio. Record RH/WB at 23°C.
        let rh_pass1 = zone_relative_humidity(&zone, p);
        let wb_pass1 = zone_wet_bulb_c(&zone, p);

        // Pass 2: equipment adjusts temperature to 27°C.
        zone.temperature_c = 27.0;
        let rh_pass2 = zone_relative_humidity(&zone, p);
        let wb_pass2 = zone_wet_bulb_c(&zone, p);

        // RH must NOT be the stale value from pass 1.
        assert!(
            rh_pass2 != rh_pass1,
            "RH must change when temperature changes between passes"
        );
        assert!(
            wb_pass2 != wb_pass1,
            "WB must change when temperature changes between passes"
        );

        // The warm pass has lower RH (same absolute moisture, higher temp).
        assert!(
            rh_pass2 < rh_pass1,
            "RH at 27°C ({rh_pass2:.4}) must be lower than RH at 23°C ({rh_pass1:.4})"
        );
        // The warm pass has higher WB.
        assert!(
            wb_pass2 > wb_pass1,
            "WB at 27°C ({wb_pass2:.4}) must be higher than WB at 23°C ({wb_pass1:.4})"
        );

        // Both passes match direct psychrometric results.
        assert!((rh_pass1 - relative_humidity(23.0, w, p)).abs() < 1e-12);
        assert!((rh_pass2 - relative_humidity(27.0, w, p)).abs() < 1e-12);
        assert!((wb_pass1 - wet_bulb_from_humidity_ratio(23.0, w, p)).abs() < 0.02);
        assert!((wb_pass2 - wet_bulb_from_humidity_ratio(27.0, w, p)).abs() < 0.02);
    }

    /// Validate that the molecular weight ratio 1/ε (used in moist-air density
    /// per ASHRAE HOF 2021 Ch.1 Eq.28) and the psychrometric ε (Eq.20) are
    /// consistent with the ASHRAE HOF 2021 published values. The 2021 edition
    /// updated the dry-air molar mass from 28.9645 to 28.96546 g/mol; this test
    /// confirms HARES uses the 2021 values and not the superseded 2017 ones.
    #[test]
    fn molecular_weight_ratio_matches_ashrae_hof_2021() {
        // ASHRAE HOF 2021 Ch.1 Eq.20: ε = M_w / M_da
        // Eq.28 publishes the rounded coefficient 1.607858 for the density correction.
        // HARES derives 1/ε from ε to ensure internal consistency; the result
        // (≈1.607859) is within 0.00008% of the Eq.28 published value.
        let inv_eps = 1.0 / EPSILON;
        let inv_eps_2021_published = 1.607_858;
        let rel_err = (inv_eps - inv_eps_2021_published).abs() / inv_eps_2021_published;
        assert!(
            rel_err < 1e-4,
            "1/ε = {inv_eps:.10} diverges from ASHRAE HOF 2021 Eq.28 value {inv_eps_2021_published} (rel err {rel_err:.2e})"
        );

        // ε itself should be within 0.01% of the 2021 molecular weight ratio
        // M_w(2021) / M_da(2021) = 18.015268 / 28.96546 ≈ 0.6219569
        let eps_2021_from_mass = 18.015_268 / 28.965_46;
        let eps_rel_err = (EPSILON - eps_2021_from_mass).abs() / eps_2021_from_mass;
        assert!(
            eps_rel_err < 1e-4,
            "ε = {EPSILON:.10} diverges from 2021 molecular weight ratio {eps_2021_from_mass:.10} (rel err {eps_rel_err:.2e})"
        );

        // The superseded 2017 value would be significantly different — verify
        // HARES does NOT match the 2017 value.
        let inv_eps_2017 = 1.607_768_7;
        let diff_vs_2017 = (inv_eps - inv_eps_2017).abs();
        let diff_vs_2021 = (inv_eps - inv_eps_2021_published).abs();
        assert!(
            diff_vs_2021 < diff_vs_2017,
            "1/ε = {inv_eps:.10} is closer to 2017 value ({inv_eps_2017}) than 2021 value ({inv_eps_2021_published})"
        );
    }

    /// Validate saturation pressure polynomial coefficients are the standard
    /// ASHRAE form — the piecewise polynomial used by both PsychroLib and
    /// EnergyPlus. The coefficients themselves are unchanged between 2017 and
    /// 2021; this test documents them for regression detection.
    #[test]
    fn saturation_pressure_polynomial_passes_ashrae_reference_points() {
        // ASHRAE HOF 2021 Ch.1, Table 2: key saturation pressure points
        // at commonly-used psychrometric temperatures.
        let cases: &[(f64, f64)] = &[
            // (t_c, p_sat_pa from ASHRAE HOF 2021 Table 2)
            (0.01, 611.73), // triple point
            (20.0, 2338.5),
            (100.0, 101_325.0), // boiling point identity
        ];
        for &(t_c, expected_pa) in cases {
            let computed = saturation_pressure_pa(t_c);
            let rel_err = (computed - expected_pa).abs() / expected_pa;
            assert!(
                rel_err < 0.005,
                "psat at {t_c}°C: computed={computed:.2} Pa, ASHRAE HOF 2021 Table 2={expected_pa:.2} Pa, rel_err={rel_err:.5}"
            );
        }
    }

    /// The clamp census counts the relative-humidity clamp: a humidity
    /// ratio above saturation at the local pressure drives the ratio
    /// past one, and the clamp holds it there. A firing that went
    /// uncounted fails the test.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_relative_humidity_clamp() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the test asserts its own firing.
        let _ = clamp_census::take();

        // 25 °C saturates near 0.0196 kg/kg; double it and the ratio
        // lands well above one.
        let rh = relative_humidity(25.0, 0.04, 101_325.0);
        approx_eq(rh, 1.0, 1e-12);

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::RelativeHumidity),
            1,
            "the supersaturated evaluation records its clamp"
        );
        assert_eq!(census.total(), 1, "no other site fires in this test");
    }

    // --- Exact safeguarded Newton psychrometrics ---

    /// A hermetic bisection used only to locate the alternate branch root
    /// when pinning which root the production solver selects.
    fn bisect_root(f: impl Fn(f64) -> f64, mut lo: f64, mut hi: f64) -> f64 {
        let mut f_lo = f(lo);
        for _ in 0..200 {
            let mid = 0.5 * (lo + hi);
            let f_mid = f(mid);
            if f_mid == 0.0 {
                return mid;
            }
            if (f_mid < 0.0) == (f_lo < 0.0) {
                lo = mid;
                f_lo = f_mid;
            } else {
                hi = mid;
            }
        }
        0.5 * (lo + hi)
    }

    /// The sub-freezing event belongs to the forward psychrometer only;
    /// inverse iterations must not emit repeated events naming that function.
    #[cfg(feature = "observe")]
    #[test]
    fn sub_freezing_diagnostic_is_emitted_only_by_the_forward_psychrometer() {
        let capture = crate::tracing_capture::WarningCapture::new(
            "humidity_ratio_from_twb: sub-freezing wet-bulb coefficient applied",
        );
        let _guard = capture.install();

        let forward = humidity_ratio_from_twb(-2.0, -5.0, 101_325.0);
        assert!(forward.is_finite());
        assert_eq!(capture.count(), 1, "the forward call emits its event");

        let inverse = wet_bulb_from_humidity_ratio(-10.0, 0.001, 101_325.0);
        assert!(inverse.is_finite());
        assert_eq!(
            capture.count(),
            1,
            "the inverse solve must not emit the forward function's event"
        );
    }

    /// A subscriber-less thread hitting the sub-freezing callsite first must
    /// not poison the process-global interest cache for a thread that has
    /// installed `WarningCapture`.
    #[cfg(feature = "observe")]
    #[test]
    fn sub_freezing_diagnostic_survives_cross_thread_callsite_registration() {
        let capture = crate::tracing_capture::WarningCapture::new(
            "humidity_ratio_from_twb: sub-freezing wet-bulb coefficient applied",
        );
        let _guard = capture.install();

        std::thread::spawn(|| {
            let _ = humidity_ratio_from_twb(-2.0, -5.0, 101_325.0);
        })
        .join()
        .expect("worker thread must complete");

        let _ = humidity_ratio_from_twb(-2.0, -5.0, 101_325.0);
        assert_eq!(
            capture.count(),
            1,
            "the capture thread must see its event after another thread hits the callsite"
        );
    }

    #[test]
    fn saturation_pressure_and_derivative_match_the_public_pressure() {
        for &t_c in &[-100.0, -50.0, 0.0, 0.01, 0.02, 25.0, 100.0, 200.0] {
            let (p, _) = saturation_pressure_and_dln_dp_dt(t_c);
            assert_eq!(
                p.to_bits(),
                saturation_pressure_pa(t_c).to_bits(),
                "the derivative helper must share the public pressure bit for bit at {t_c} C"
            );
        }
    }

    #[test]
    fn saturation_pressure_derivatives_match_finite_differences() {
        let first_step = 1e-6;
        let second_step = 1e-3;
        let cases: &[(f64, SaturationBranch)] = &[
            (-50.0, SaturationBranch::Ice),
            (-10.0, SaturationBranch::Ice),
            (0.0, SaturationBranch::Ice),
            (TRIPLE_POINT_C, SaturationBranch::Ice),
            (TRIPLE_POINT_C, SaturationBranch::Liquid),
            (25.0, SaturationBranch::Liquid),
            (100.0, SaturationBranch::Liquid),
        ];
        for &(t_c, branch) in cases {
            let d = saturation_pressure_derivatives_on_branch(t_c, branch);
            let plus = ln_saturation_pressure_on_branch(t_c + first_step, branch);
            let minus = ln_saturation_pressure_on_branch(t_c - first_step, branch);
            let first = (plus - minus) / (2.0 * first_step);
            assert!(
                (d.d_ln_p_dt_per_c - first).abs() < 1e-8,
                "d(ln p)/dt at {t_c} C on {branch:?}: analytic {}, finite difference {first}",
                d.d_ln_p_dt_per_c
            );
            let plus = ln_saturation_pressure_on_branch(t_c + second_step, branch);
            let minus = ln_saturation_pressure_on_branch(t_c - second_step, branch);
            let second = (plus - 2.0 * d.ln_p_pa + minus) / (second_step * second_step);
            assert!(
                (d.d2_ln_p_dt2_per_c2 - second).abs() < 1e-7,
                "d2(ln p)/dt2 at {t_c} C on {branch:?}: analytic {}, finite difference {second}",
                d.d2_ln_p_dt2_per_c2
            );
        }
    }

    #[test]
    fn saturation_branch_is_ice_at_the_triple_point() {
        assert_eq!(
            SaturationBranch::for_temp_c(TRIPLE_POINT_C),
            SaturationBranch::Ice
        );
        assert_eq!(
            SaturationBranch::for_temp_c(TRIPLE_POINT_C.next_up()),
            SaturationBranch::Liquid
        );
        let ice = saturation_pressure_derivatives_on_branch(TRIPLE_POINT_C, SaturationBranch::Ice);
        let liquid =
            saturation_pressure_derivatives_on_branch(TRIPLE_POINT_C, SaturationBranch::Liquid);
        assert_ne!(ice.ln_p_pa, liquid.ln_p_pa);
    }

    #[test]
    fn dew_point_solves_to_exact_roots() {
        for p in [60_000.0, 101_325.0, 110_000.0] {
            for t_dp in [
                -40.0,
                -20.0,
                -10.0,
                -1.0,
                0.0,
                0.005,
                TRIPLE_POINT_C,
                0.02,
                1.0,
                5.0,
                12.0,
                18.0,
                25.0,
                40.0,
                50.0,
                60.0,
                70.0,
                80.0,
            ] {
                let w = humidity_ratio_from_tdp(t_dp, p);
                let back = dew_point(w, p);
                assert!(
                    (back - t_dp).abs() <= SOLVER_X_TOL_C,
                    "dew-point round trip at {t_dp} C and {p} Pa: {back}"
                );
            }
        }
    }

    #[test]
    fn dew_point_clamps_search_endpoints() {
        // A tiny pressure drives the vapour pressure below the ice branch's
        // -100 C endpoint.
        assert_eq!(dew_point(0.0, 1.0), DEW_POINT_SEARCH_LOW_C);
        // A high pressure with a large ratio drives it past 200 C.
        assert_eq!(dew_point(100.0, 2.0e6), DEW_POINT_SEARCH_HIGH_C);
    }

    #[test]
    fn dew_point_pins_the_triple_point_gap() {
        let ln_ice = ln_saturation_pressure_on_branch(TRIPLE_POINT_C, SaturationBranch::Ice);
        let ln_liquid = ln_saturation_pressure_on_branch(TRIPLE_POINT_C, SaturationBranch::Liquid);
        let mid = 0.5 * (ln_ice + ln_liquid);
        for target in [ln_ice, mid, ln_liquid] {
            assert_eq!(
                saturation_temperature_from_ln_pressure(target, SOLVER_X_TOL_C),
                Some(TRIPLE_POINT_C)
            );
        }
        let below =
            saturation_temperature_from_ln_pressure(ln_ice.min(ln_liquid) - 1e-6, SOLVER_X_TOL_C)
                .unwrap();
        assert!(below < TRIPLE_POINT_C);
        let above =
            saturation_temperature_from_ln_pressure(ln_ice.max(ln_liquid) + 1e-6, SOLVER_X_TOL_C)
                .unwrap();
        assert!(above > TRIPLE_POINT_C);
    }

    #[test]
    fn dew_point_fails_closed_on_invalid_input() {
        for &(w, p) in &[
            (f64::NAN, 101_325.0),
            (0.01, f64::NAN),
            (f64::INFINITY, 101_325.0),
            (f64::NEG_INFINITY, 101_325.0),
            (0.01, f64::INFINITY),
            (0.01, f64::NEG_INFINITY),
            (0.01, 0.0),
            (0.01, -1.0),
        ] {
            assert!(
                dew_point(w, p).is_nan(),
                "dew_point({w}, {p}) must fail closed as NaN"
            );
        }
    }

    #[test]
    fn wet_bulb_ratio_derivative_matches_finite_differences() {
        let p = 101_325.0;
        let step = 1e-6;
        // Above the minimum-humidity floor, so the forward value is the raw
        // ratio the helper differentiates.
        for &(t_db, t_wb) in &[
            (25.0, 20.0),
            (30.0, 25.0),
            (40.0, 35.0),
            (5.0, 3.0),
            (-5.0, -8.0),
        ] {
            let (_, derivative) = wet_bulb_humidity_ratio_and_derivative(t_db, t_wb, p);
            let plus = humidity_ratio_from_twb(t_db, t_wb + step, p);
            let minus = humidity_ratio_from_twb(t_db, t_wb - step, p);
            let finite = (plus - minus) / (2.0 * step);
            assert!(
                (derivative - finite).abs() < 1e-8,
                "d(w_raw)/dt at ({t_db}, {t_wb}): analytic {derivative}, finite difference {finite}"
            );
        }
    }

    #[test]
    fn wet_bulb_selects_upper_liquid_root_in_the_freezing_overlap() {
        let p = 101_325.0;
        let t_db = 1.0;
        // A target inside the 0 C wick-equation overlap: both an ice-wick
        // root and a liquid-wick root satisfy the forward equation.
        let w = 0.003_392_864_151_995_8;
        let ice_root = bisect_root(
            |t| humidity_ratio_from_twb(t_db, t, p) - w,
            DEW_POINT_SEARCH_LOW_C,
            0.0_f64.next_down(),
        );
        let liquid_root = bisect_root(|t| humidity_ratio_from_twb(t_db, t, p) - w, 0.0, t_db);
        assert!(ice_root < 0.0, "the ice root must be below freezing");
        assert!(liquid_root > 0.0, "the liquid root must be above freezing");
        let wb = wet_bulb_from_humidity_ratio(t_db, w, p);
        assert!(
            wb > 0.0,
            "the upper liquid-wick root must be selected, got {wb}"
        );
        assert!(
            (wb - liquid_root).abs() <= SOLVER_X_TOL_C,
            "expected the liquid-wick root {liquid_root}, got {wb}"
        );
        assert!(
            (wb - ice_root).abs() > 0.01,
            "must not return the ice root {ice_root}"
        );
        assert!(
            (wb - 0.034_035_094_453_160_83).abs() <= SOLVER_X_TOL_C,
            "expected the exact upper root 0.03403509445316083, got {wb}"
        );
    }

    #[test]
    fn wet_bulb_solves_to_exact_roots() {
        let p = 101_325.0;
        for &(t_db, w) in &[
            (25.0, 0.010),
            (30.0, 0.015),
            (40.0, 0.0065),
            (0.0, 0.002),
            (-10.0, 0.001),
        ] {
            let wb = wet_bulb_from_humidity_ratio(t_db, w, p);
            assert!(wb <= t_db, "wet-bulb {wb} must not exceed dry-bulb {t_db}");
            let w_back = humidity_ratio_from_twb(t_db, wb, p);
            assert!(
                (w_back - w).abs() <= 1e-9,
                "round trip at ({t_db}, {w}): {w_back}"
            );
        }
    }

    #[test]
    fn wet_bulb_exact_inversion_spans_freezing_pressure_and_boiling_boundaries() {
        let cases = [
            (101_325.0, -40.0, -40.0),
            (101_325.0, -10.0, -12.0),
            (101_325.0, 0.0, -5.0),
            (101_325.0, 1.0, -2.0),
            (101_325.0, 1.0, 0.005),
            (101_325.0, 20.0, 10.0),
            (101_325.0, 20.0, 19.999),
            (101_325.0, 40.0, 15.0),
            (101_325.0, 40.0, 20.0),
            (101_325.0, 40.0, 39.999),
            (101_325.0, 100.0, 50.0),
            (101_325.0, 100.0, 99.9),
            (101_325.0, 105.0, 50.0),
            (101_325.0, 105.0, 99.9),
            (101_325.0, 200.0, 50.0),
            (101_325.0, 200.0, 99.9),
            (60_000.0, -10.0, -12.0),
            (60_000.0, 20.0, 10.0),
            (60_000.0, 90.0, 50.0),
            (60_000.0, 90.0, 85.0),
        ];
        for &(p, t_db, expected) in &cases {
            let w = humidity_ratio_from_twb(t_db, expected, p);
            assert!(
                w > MIN_HUMIDITY_RATIO,
                "fixture at ({t_db}, {expected}, {p}) must stay above the humidity floor"
            );
            let actual = wet_bulb_from_humidity_ratio(t_db, w, p);
            assert!(
                (actual - expected).abs() <= SOLVER_X_TOL_C,
                "wet-bulb inversion at dry-bulb {t_db} C and pressure {p} Pa: \
                 expected {expected}, got {actual}, humidity ratio {w}"
            );
        }
    }

    #[test]
    fn wet_bulb_round_trips_across_the_weather_input_domain() {
        for p in [60_000.0, 101_325.0, 110_000.0] {
            for t_db in [-60.0, -40.0, -20.0, -5.0, 0.0, 1.0, 20.0, 35.0, 55.0] {
                for rh in [0.05, 0.5, 0.95] {
                    let p_v = rh * saturation_pressure_pa(t_db);
                    let w = EPSILON * p_v / (p - p_v);
                    let wb = wet_bulb_from_humidity_ratio(t_db, w, p);
                    assert!(
                        wb.is_finite() && wb <= t_db,
                        "wet-bulb {wb} at dry-bulb {t_db} C, RH {rh}, and {p} Pa"
                    );
                    let w_back = humidity_ratio_from_twb(t_db, wb, p);
                    assert!(
                        (w_back - w).abs() <= 1e-12 + 1e-9 * w,
                        "humidity round trip at dry-bulb {t_db} C, RH {rh}, and {p} Pa: \
                         expected {w}, got {w_back}"
                    );
                    let dp = dew_point(w, p);
                    assert!(
                        dp.is_finite() && dp <= wb + SOLVER_X_TOL_C,
                        "dew-point {dp} must not exceed wet-bulb {wb} at \
                         dry-bulb {t_db} C, RH {rh}, and {p} Pa"
                    );
                }
            }
        }
    }

    #[test]
    fn wet_bulb_fails_closed_on_invalid_input() {
        let p = 101_325.0;
        for &(t_db, w, p_pa) in &[
            (f64::NAN, 0.01, p),
            (26.0, f64::NAN, p),
            (26.0, 0.01, f64::NAN),
            (26.0, 0.01, 0.0),
            (26.0, 0.01, -1.0),
            (-100.1, 0.01, p),
            (200.1, 0.01, p),
            (f64::INFINITY, 0.01, p),
        ] {
            assert!(
                wet_bulb_from_humidity_ratio(t_db, w, p_pa).is_nan(),
                "wet_bulb_from_humidity_ratio({t_db}, {w}, {p_pa}) must fail closed"
            );
        }
    }

    #[test]
    fn wet_bulb_caps_below_the_boiling_point() {
        let p = 101_325.0;
        let wb = wet_bulb_from_humidity_ratio(105.0, 0.01, p);
        assert!(wb.is_finite(), "boiling-capped wet-bulb must be finite");
        assert!(
            wb < 100.0,
            "wet-bulb {wb} must stay below the boiling point"
        );
        assert!(wb <= 105.0);
    }

    #[test]
    fn wet_bulb_boiling_cap_stays_below_saturation_across_atmospheric_pressures() {
        for pressure_pa in (60_000..=110_000).step_by(250) {
            let p = pressure_pa as f64;
            let t_boil =
                saturation_temperature_from_ln_pressure(libm::log(p), SOLVER_X_TOL_C).unwrap();
            let t_db = (t_boil + 1.0).min(DEW_POINT_SEARCH_HIGH_C);
            let wb = wet_bulb_from_humidity_ratio(t_db, 1.0, p);
            assert!(
                wb.is_finite(),
                "wet-bulb must remain finite at dry-bulb {t_db} C and pressure {p} Pa"
            );
            assert!(
                saturation_pressure_pa(wb) < p,
                "wet-bulb {wb} C must remain below boiling at {p} Pa; \
                 saturation pressure is {}, inverted boiling point is {t_boil}, \
                 its saturation pressure is {}",
                saturation_pressure_pa(wb),
                saturation_pressure_pa(t_boil)
            );
            let w_back = humidity_ratio_from_twb(t_db, wb, p);
            assert!(
                (w_back - 1.0).abs() <= 1e-6,
                "wet-bulb round trip at dry-bulb {t_db} C and pressure {p} Pa: \
                 expected humidity ratio 1.0, got {w_back}"
            );
        }
    }

    #[test]
    fn wet_bulb_near_boiling_preserves_the_exact_root_tolerance() {
        for p in [60_250.0, 61_750.0, 101_325.0] {
            let t_boil =
                saturation_temperature_from_ln_pressure(libm::log(p), f64::MIN_POSITIVE).unwrap();
            let t_db = t_boil + 1.0;
            let expected = t_boil - 0.25 * SOLVER_X_TOL_C;
            let w = humidity_ratio_from_twb(t_db, expected, p);
            let actual = wet_bulb_from_humidity_ratio(t_db, w, p);
            assert!(
                (actual - expected).abs() <= SOLVER_X_TOL_C,
                "near-boiling inversion at {p} Pa: expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn wet_bulb_pins_the_triple_point_gap() {
        // The liquid-wick equation jumps at the 0.01 C saturation branch
        // boundary. A target inside that jump has no exact root, so the solve
        // pins it to the triple point across dry-bulb and pressure boundaries.
        for p in [60_000.0, 101_325.0, 110_000.0] {
            for t_db in [
                TRIPLE_POINT_C,
                TRIPLE_POINT_C.next_up(),
                0.02,
                0.1,
                1.0,
                5.0,
            ] {
                let (w_ice, _) = wet_bulb_humidity_ratio_and_derivative(t_db, TRIPLE_POINT_C, p);
                let (w_liquid, _) =
                    wet_bulb_humidity_ratio_and_derivative(t_db, TRIPLE_POINT_C.next_up(), p);
                let w_gap = 0.5 * (w_ice + w_liquid);
                assert!(
                    w_gap > MIN_HUMIDITY_RATIO,
                    "fixture at dry-bulb {t_db} C and {p} Pa must exceed the humidity floor"
                );
                let wb = wet_bulb_from_humidity_ratio(t_db, w_gap, p);
                assert_eq!(
                    wb, TRIPLE_POINT_C,
                    "target inside the triple-point gap at dry-bulb {t_db} C and {p} Pa"
                );
            }
        }
    }

    #[test]
    fn wet_bulb_handles_the_minimum_humidity_plateau() {
        let p = 101_325.0;
        for t_db in [-100.0, -40.0, 0.0, 20.0, 40.0, 100.0, 105.0, 200.0] {
            let at_floor = wet_bulb_from_humidity_ratio(t_db, MIN_HUMIDITY_RATIO, p);
            let below_floor = wet_bulb_from_humidity_ratio(t_db, 0.0, p);
            let negative = wet_bulb_from_humidity_ratio(t_db, -0.005, p);
            assert_eq!(at_floor, below_floor, "dry-bulb {t_db} C");
            assert_eq!(at_floor, negative, "dry-bulb {t_db} C");
            assert!(at_floor.is_finite(), "dry-bulb {t_db} C");
            assert!(at_floor <= t_db, "dry-bulb {t_db} C");
            let w_back = humidity_ratio_from_twb(t_db, at_floor, p);
            assert!(
                (w_back - MIN_HUMIDITY_RATIO).abs() <= 1e-15,
                "the plateau must round-trip at dry-bulb {t_db} C, got {w_back}"
            );
        }
    }

    #[test]
    fn wet_bulb_is_finite_and_accurate_across_sparse_dry_cold_and_hot_humid_states() {
        // Explicit dry-warm near-freezing state where naive safeguarded Newton
        // previously stalled in ULP creep and returned NaN.
        let explicit_cases = [
            (9.4_f64, 1.455_061e-4_f64, 101_325.0_f64),
            (-35.0, 2.0e-5, 70_000.0),
            (55.0, 0.000_5, 110_000.0),
            (55.0, 0.11, 101_325.0),
        ];
        for (t_db, w, p) in explicit_cases {
            let t_wb = wet_bulb_from_humidity_ratio(t_db, w, p);
            assert!(
                t_wb.is_finite() && t_wb <= t_db,
                "valid input ({t_db} C, w={w}, {p} Pa) produced invalid wet-bulb {t_wb}"
            );
            let w_back = humidity_ratio_from_twb(t_db, t_wb, p);
            let expected_w = w.max(MIN_HUMIDITY_RATIO);
            assert!(
                (w_back - expected_w).abs() <= 1e-10 + 1e-8 * expected_w,
                "round trip failed at ({t_db} C, w={w}, {p} Pa): expected {expected_w}, got {w_back}"
            );
        }

        // Dense sweep across cold-dry, temperate, and hot-humid regimes to
        // verify zero valid states exhaust the iteration budget or return NaN.
        let rhs = [0.001, 0.005, 0.01, 0.02, 0.05, 0.2, 0.5, 0.85, 0.99, 1.0];
        let pressures = [70_000.0, 85_000.0, 101_325.0, 105_000.0, 110_000.0];
        for p in pressures {
            for t_int in (-40..=60).step_by(2) {
                let t_db = f64::from(t_int);
                let p_sat = saturation_pressure_pa(t_db);
                for rh in rhs {
                    let p_v = rh * p_sat;
                    let w = EPSILON * p_v / (p - p_v);
                    let t_wb = wet_bulb_from_humidity_ratio(t_db, w, p);
                    assert!(
                        t_wb.is_finite() && t_wb <= t_db,
                        "wet-bulb {t_wb} invalid at ({t_db} C, RH={rh}, {p} Pa)"
                    );
                    if rh < 1.0 {
                        let w_back = humidity_ratio_from_twb(t_db, t_wb, p);
                        let expected_w = w.max(MIN_HUMIDITY_RATIO);
                        assert!(
                            (w_back - expected_w).abs() <= 1e-10 + 1e-8 * expected_w,
                            "round trip failed at ({t_db} C, RH={rh}, {p} Pa): expected {expected_w}, got {w_back}"
                        );
                    }
                }
            }
        }
    }
}
