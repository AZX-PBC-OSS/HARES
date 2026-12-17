//! Unit definitions and type aliases built on the `uom` crate.
//!
//! Boundary policy:
//! - Public API boundaries between crates should prefer typed `uom` quantities.
//! - Inner-loop kernels may use raw `f64` for performance/ergonomics when the unit
//!   is explicit in the function name/signature/docs.
//! - This module provides aliases and helpers so boundary conversions stay explicit.

use uom::si::area::{square_foot, square_meter};
use uom::si::f64::{
    Area as UomArea, Energy as UomEnergy, HeatCapacity as UomHeatCapacity,
    HeatTransfer as UomHeatTransfer, Length as UomLength, MassDensity as UomMassDensity,
    MassRate as UomMassRate, Power as UomPower, Pressure as UomPressure,
    SpecificHeatCapacity as UomSpecificHeatCapacity, ThermodynamicTemperature as UomTemperature,
    Velocity as UomVelocity, Volume as UomVolume,
};
use uom::si::heat_transfer::{
    btu_it_per_hour_square_foot_degree_fahrenheit, watt_per_square_meter_kelvin,
};
use uom::si::length::{centimeter, foot, inch, meter, millimeter};
use uom::si::mass_density::{kilogram_per_cubic_meter, pound_per_cubic_foot};
use uom::si::power::watt;
use uom::si::pressure::pascal;
use uom::si::specific_heat_capacity::{
    btu_per_pound_degree_fahrenheit, joule_per_kilogram_kelvin, kilojoule_per_kilogram_kelvin,
};
use uom::si::thermodynamic_temperature::{degree_celsius, kelvin};
use uom::si::volume::{cubic_foot, cubic_meter, gallon, liter};

pub type Temperature = UomTemperature;
pub type Power = UomPower;
pub type Energy = UomEnergy;
pub type Pressure = UomPressure;
pub type MassFlowRate = UomMassRate;
pub type Length = UomLength;
pub type Area = UomArea;
pub type Volume = UomVolume;
pub type Velocity = UomVelocity;
pub type HeatCapacity = UomHeatCapacity;

// ---------------------------------------------------------------------------
// Typed uom helpers (existing)
// ---------------------------------------------------------------------------

pub fn temperature_from_celsius(value_c: f64) -> Temperature {
    Temperature::new::<degree_celsius>(value_c)
}

pub fn temperature_to_celsius(value: Temperature) -> f64 {
    value.get::<degree_celsius>()
}

pub fn temperature_from_kelvin(value_k: f64) -> Temperature {
    Temperature::new::<kelvin>(value_k)
}

pub fn temperature_to_kelvin(value: Temperature) -> f64 {
    value.get::<kelvin>()
}

pub fn pressure_from_pascal(value_pa: f64) -> Pressure {
    Pressure::new::<pascal>(value_pa)
}

pub fn pressure_to_pascal(value: Pressure) -> f64 {
    value.get::<pascal>()
}

// ---------------------------------------------------------------------------
// Plain f64 conversion functions for ergonomic use at callsites.
// Uses uom internally where possible; manual factors only where uom lacks
// direct support (R-value, conductivity per-inch, BTU/h→W).
// ---------------------------------------------------------------------------

// --- Area ---

#[inline]
pub fn area_ft2_to_m2(ft2: f64) -> f64 {
    UomArea::new::<square_foot>(ft2).get::<square_meter>()
}

#[inline]
pub fn area_m2_to_ft2(m2: f64) -> f64 {
    UomArea::new::<square_meter>(m2).get::<square_foot>()
}

// --- Length ---

#[inline]
pub fn length_ft_to_m(ft: f64) -> f64 {
    UomLength::new::<foot>(ft).get::<meter>()
}

#[inline]
pub fn length_m_to_ft(m: f64) -> f64 {
    UomLength::new::<meter>(m).get::<foot>()
}

#[inline]
pub fn length_in_to_m(inches: f64) -> f64 {
    UomLength::new::<inch>(inches).get::<meter>()
}

#[inline]
pub fn length_cm_to_m(cm: f64) -> f64 {
    UomLength::new::<centimeter>(cm).get::<meter>()
}

#[inline]
pub fn length_mm_to_m(mm: f64) -> f64 {
    UomLength::new::<millimeter>(mm).get::<meter>()
}

/// Convert a length in metres to millimetres via `uom` (exact SI: 1 m = 1000 mm).
///
/// Used for the depth-encoding scheme that rounds foundation depths to the
/// nearest millimetre (see `hares-envelope::boundary_rc`). Prefer this over a
/// bare `* 1000.0` so the conversion factor has one home and the magnitude is
/// checked by the type system.
#[inline]
pub fn length_m_to_mm(m: f64) -> f64 {
    UomLength::new::<meter>(m).get::<millimeter>()
}

// --- Power (BTU/h ↔ W) ---
// `uom`'s Power module does not include BTU/h, so HARES defines the unit
// once in `hares-types::si_units` (0.293_071_07 W, the parent factor) and
// converts through it.

#[inline]
pub fn power_btu_h_to_w(btu_h: f64) -> f64 {
    UomPower::new::<hares_types::si_units::power::btu_it_per_hour>(btu_h).get::<watt>()
}

#[inline]
pub fn power_w_to_btu_h(w: f64) -> f64 {
    UomPower::new::<watt>(w).get::<hares_types::si_units::power::btu_it_per_hour>()
}

#[inline]
pub fn power_btu_h_to_kbtu_h(btu_h: f64) -> f64 {
    btu_h * 0.001
}

// --- Thermal resistance (R-value) and transmittance (U-value) ---
// R: hr·ft²·°F/BTU → m²·K/W
// U: BTU/(hr·ft²·°F) → W/(m²·K)
// uom has HeatTransfer (U-value) with the exact unit, so we use that.

#[inline]
pub fn u_value_ip_to_si(u_ip: f64) -> f64 {
    UomHeatTransfer::new::<btu_it_per_hour_square_foot_degree_fahrenheit>(u_ip)
        .get::<watt_per_square_meter_kelvin>()
}

#[inline]
pub fn r_value_ip_to_si(r_ip: f64) -> f64 {
    // R = 1/U, so convert U=1/r_ip from IP to SI, then invert.
    1.0 / u_value_ip_to_si(1.0 / r_ip)
}

// --- Thermal conductivity ---
// BTU/(hr·ft·°F) → W/(m·K):  factor derived from the IT BTU definition
// (1055.05585262 / (3600 * 0.3048 * 5/9) = 1.73073466637...).
// uom's ThermalConductivity has no BTU-based units, so manual constant.
pub(crate) const CONDUCTIVITY_BTU_HR_FT_F_TO_W_M_K: f64 = 1.730_734_666;

// BTU·in/(hr·ft²·°F) → W/(m·K):  = above / 12.
const CONDUCTIVITY_BTU_IN_HR_FT2_F_TO_W_M_K: f64 = 0.144_227_91;

#[inline]
pub fn conductivity_btu_h_ft_f_to_w_m_k(k: f64) -> f64 {
    k * CONDUCTIVITY_BTU_HR_FT_F_TO_W_M_K
}

#[inline]
pub fn conductivity_btu_in_h_ft2_f_to_w_m_k(k: f64) -> f64 {
    k * CONDUCTIVITY_BTU_IN_HR_FT2_F_TO_W_M_K
}

// --- Density ---

#[inline]
pub fn density_lb_ft3_to_kg_m3(rho: f64) -> f64 {
    UomMassDensity::new::<pound_per_cubic_foot>(rho).get::<kilogram_per_cubic_meter>()
}

// --- Specific heat ---

#[inline]
pub fn specific_heat_btu_lb_f_to_j_kg_k(cp: f64) -> f64 {
    UomSpecificHeatCapacity::new::<btu_per_pound_degree_fahrenheit>(cp)
        .get::<joule_per_kilogram_kelvin>()
}

#[inline]
pub fn specific_heat_kj_kg_k_to_j_kg_k(kj: f64) -> f64 {
    UomSpecificHeatCapacity::new::<kilojoule_per_kilogram_kelvin>(kj)
        .get::<joule_per_kilogram_kelvin>()
}

// --- Volume ---

#[inline]
pub fn volume_ft3_to_m3(ft3: f64) -> f64 {
    UomVolume::new::<cubic_foot>(ft3).get::<cubic_meter>()
}

#[inline]
pub fn volume_m3_to_ft3(m3: f64) -> f64 {
    UomVolume::new::<cubic_meter>(m3).get::<cubic_foot>()
}

#[inline]
pub fn volume_gal_to_m3(gal: f64) -> f64 {
    UomVolume::new::<gallon>(gal).get::<cubic_meter>()
}

#[inline]
pub fn volume_gal_to_l(gal: f64) -> f64 {
    UomVolume::new::<gallon>(gal).get::<liter>()
}

#[inline]
pub fn volume_m3_to_l(m3: f64) -> f64 {
    UomVolume::new::<cubic_meter>(m3).get::<liter>()
}

#[inline]
pub fn volume_l_to_m3(l: f64) -> f64 {
    UomVolume::new::<liter>(l).get::<cubic_meter>()
}

// --- Temperature (plain f64) ---

/// Fahrenheit to Celsius through the faithful formula
/// `(t - 32.0) * 5.0 / 9.0`, not the `uom` conversion: `uom` reaches
/// Celsius through the kelvin base with its rounded offset constants
/// (`(t + 459.67) * 5/9 - 273.15`), whose rounding leaves the result
/// ulps off the formula's exact value (70 F converted to
/// 21.1111111111112 instead of 21.111111111111114, 25 ulps high; found
/// by the Fahrenheit setpoint test's independent bit pin).
#[inline]
pub const fn temperature_f_to_c(f: f64) -> f64 {
    (f - 32.0) * 5.0 / 9.0
}

#[inline]
pub fn temperature_c_to_f(c: f64) -> f64 {
    c * 9.0 / 5.0 + 32.0
}

/// Temperature delta conversion: °C range → °F range (multiply by 9/5, no +32 offset).
#[inline]
pub fn temperature_delta_c_to_f(delta_c: f64) -> f64 {
    delta_c * 9.0 / 5.0
}

// --- Composite: BTU/(hr·°F) → W/K ---
// Used for water-heater UA conversions.  1 BTU/(hr·°F) = 0.293_071_07 * 9/5 W/K.
#[inline]
pub fn btu_hr_per_f_to_w_per_k(x: f64) -> f64 {
    x * power_btu_h_to_w(1.0) * 9.0 / 5.0
}

// --- Power → annual energy (W → kWh/year, Btuh → therms/year) ---
// Used for HPXML PlugLoadUnits / PoolHeaterUnits parsing where W and Btuh
// are power units that must be converted to annual energy equivalents.
// 1 year = 8760 h (non-leap).

const HOURS_PER_YEAR: f64 = 8760.0;

/// Convert power in watts to annual energy in joules per year.
/// W * 8760 h/year * 3600 s/h = J/year.
#[inline]
pub fn power_watt_to_j_per_year(w: f64) -> f64 {
    w * HOURS_PER_YEAR * 3600.0
}

/// Convert power in BTU(IT)/h to annual energy in joules per year.
#[inline]
pub fn power_btuh_to_j_per_year(btuh: f64) -> f64 {
    power_watt_to_j_per_year(power_btu_h_to_w(btuh))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::approx_eq;

    #[test]
    fn celsius_and_kelvin_helpers_are_consistent() {
        let t_c = temperature_from_celsius(25.0);
        approx_eq(temperature_to_celsius(t_c), 25.0, 1e-12);
        approx_eq(temperature_to_kelvin(t_c), 298.15, 1e-10);

        let t_k = temperature_from_kelvin(273.15);
        approx_eq(temperature_to_celsius(t_k), 0.0, 1e-10);
    }

    #[test]
    fn pressure_helpers_round_trip() {
        let p = pressure_from_pascal(101_325.0);
        approx_eq(pressure_to_pascal(p), 101_325.0, 1e-9);
    }

    // --- f64 conversion tests ---

    #[test]
    fn area_ft2_m2_matches_old_constant() {
        // Old constant: 0.092_903_04
        approx_eq(area_ft2_to_m2(1.0), 0.092_903_04, 1e-12);
        approx_eq(area_m2_to_ft2(1.0), 10.763_910_416_709_722, 1e-12);
    }

    #[test]
    fn area_round_trip() {
        let original = 150.0;
        approx_eq(area_m2_to_ft2(area_ft2_to_m2(original)), original, 1e-10);
    }

    #[test]
    fn length_ft_to_m_matches() {
        // 1 ft = 0.3048 m exactly
        approx_eq(length_ft_to_m(1.0), 0.3048, 1e-12);
    }

    #[test]
    fn length_in_to_m_matches() {
        // 1 in = 0.0254 m exactly
        approx_eq(length_in_to_m(1.0), 0.0254, 1e-12);
    }

    #[test]
    fn length_mm_to_m_matches() {
        approx_eq(length_mm_to_m(1000.0), 1.0, 1e-12);
        approx_eq(length_mm_to_m(12.7), 0.0127, 1e-12);
    }

    #[test]
    fn length_m_to_mm_matches() {
        // 1 m = 1000 mm exactly (SI milli- prefix).
        approx_eq(length_m_to_mm(1.0), 1000.0, 1e-12);
        // 2.0 m = 2000 mm; sanity-check a non-unit magnitude.
        approx_eq(length_m_to_mm(2.0), 2000.0, 1e-12);
    }

    #[test]
    fn power_btu_h_to_w_matches_old_constant() {
        approx_eq(power_btu_h_to_w(1.0), 0.293_071_07, 1e-12);
        assert_eq!(power_btu_h_to_w(1.0).to_bits(), 0.293_071_07f64.to_bits());
    }

    #[test]
    fn power_w_to_btu_h_inverse() {
        approx_eq(power_w_to_btu_h(power_btu_h_to_w(1000.0)), 1000.0, 1e-8);
    }

    #[test]
    fn power_btu_h_to_kbtu_h_is_divide_by_1000() {
        approx_eq(power_btu_h_to_kbtu_h(12345.0), 12.345, 1e-12);
    }

    #[test]
    fn r_value_ip_to_si_matches_old_constant() {
        // Old constant: R_HR_FT2_F_BTU_TO_M2_K_W = 0.176_1
        // The uom-derived value should be close but more precise.
        approx_eq(r_value_ip_to_si(1.0), 0.176_1, 2e-4);
    }

    #[test]
    fn u_value_ip_to_si_matches_old_constant() {
        // Old constant: U_BTU_HR_FT2_F_TO_W_M2_K = 5.678
        // The uom value should be close.
        approx_eq(u_value_ip_to_si(1.0), 5.678, 2e-3);
    }

    #[test]
    fn r_u_value_inverse_relationship() {
        // R = 1/U in same unit system.  R(SI) for R(IP)=10 should equal 1/U(SI) for U(IP)=0.1
        let r_si = r_value_ip_to_si(10.0);
        let u_si = u_value_ip_to_si(0.1);
        approx_eq(r_si, 1.0 / u_si, 1e-12);
    }

    #[test]
    fn conductivity_btu_hr_ft_f_matches_old_constant() {
        approx_eq(conductivity_btu_h_ft_f_to_w_m_k(1.0), 1.730_734_666, 1e-12);
    }

    #[test]
    fn conductivity_btu_in_hr_ft2_f_matches_old_constant() {
        approx_eq(
            conductivity_btu_in_h_ft2_f_to_w_m_k(1.0),
            0.144_227_91,
            1e-12,
        );
    }

    #[test]
    fn density_lb_ft3_matches_old_constant() {
        // Old constant: 16.018_463_37
        approx_eq(density_lb_ft3_to_kg_m3(1.0), 16.018_463_37, 1e-5);
    }

    #[test]
    fn specific_heat_btu_lb_f_matches_old_constant() {
        // uom uses the IT BTU → 4183.9987 J/(kg·K), not the thermochemical 4186.8.
        approx_eq(
            specific_heat_btu_lb_f_to_j_kg_k(1.0),
            4_183.998_673_699_118,
            1e-9,
        );
    }

    #[test]
    fn volume_ft3_to_m3_matches() {
        // 1 ft³ ≈ 0.02831685 m³ (uom uses survey/rounded factor)
        approx_eq(volume_ft3_to_m3(1.0), 0.028_316_846_592, 1e-6);
    }

    #[test]
    fn volume_gal_to_m3_matches_old_constant() {
        // Old constant: 0.003_785_411_784.  uom: 0.003_785_412.
        approx_eq(volume_gal_to_m3(1.0), 0.003_785_411_784, 1e-6);
    }

    #[test]
    fn temperature_f_to_c_known_values() {
        approx_eq(temperature_f_to_c(32.0), 0.0, 1e-10);
        approx_eq(temperature_f_to_c(212.0), 100.0, 1e-10);
        approx_eq(temperature_f_to_c(72.0), (72.0 - 32.0) / 1.8, 1e-10);
    }

    #[test]
    fn temperature_c_to_f_known_values() {
        approx_eq(temperature_c_to_f(0.0), 32.0, 1e-10);
        approx_eq(temperature_c_to_f(100.0), 212.0, 1e-10);
        // The exact bits of the faithful formula, pinned independently of
        // the production code (0 C is exactly 32 F; 100 C exactly 212 F;
        // 23.5 C the repeating-pattern value the uom offset path missed).
        assert_eq!(temperature_c_to_f(0.0).to_bits(), 0x4040_0000_0000_0000);
        assert_eq!(temperature_c_to_f(100.0).to_bits(), 0x406A_8000_0000_0000);
        assert_eq!(
            temperature_c_to_f(23.5).to_bits(),
            (23.5f64 * 9.0 / 5.0 + 32.0).to_bits()
        );
    }

    #[test]
    fn temperature_f_c_round_trip() {
        let original = 98.6;
        approx_eq(
            temperature_c_to_f(temperature_f_to_c(original)),
            original,
            1e-10,
        );
    }

    #[test]
    fn btu_hr_per_f_to_w_per_k_matches_old_constant() {
        // Old constant: 0.293_071_07 * 9.0 / 5.0
        let expected = 0.293_071_07 * 9.0 / 5.0;
        approx_eq(btu_hr_per_f_to_w_per_k(1.0), expected, 1e-12);
    }

    #[test]
    fn power_watt_to_j_per_year_converts() {
        // 1000 W = 1 kW * 8760 h = 8760 kWh/year = 3.1536e10 J/year
        approx_eq(power_watt_to_j_per_year(1000.0), 8760.0 * 3.6e6, 1e-3);
        // 1 W = 8.76 kWh/year
        approx_eq(power_watt_to_j_per_year(1.0), 8.76 * 3.6e6, 1e-6);
    }

    #[test]
    fn power_btuh_to_j_per_year_converts() {
        // 100,000 Btuh * 8760 / 100,000 = 8760 therms/year, to the parent
        // factors' own agreement (the btu_it_per_hour rate the parent kept
        // and the therm are consistent to 5.9e-10 relative per hour, so
        // the year product agrees to about 1.4e-7 relative).
        let therms_per_year = power_btuh_to_j_per_year(100_000.0) / 105_505_600.0;
        approx_eq(therms_per_year, 8760.0, 0.01);
    }
}
