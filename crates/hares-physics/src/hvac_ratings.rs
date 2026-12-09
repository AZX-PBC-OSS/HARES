//! Seasonal cooling-efficiency rating conversions.
//!
//! Primary-source conversions between the ISO 16358-1:2013 cooling seasonal
//! performance factor (`CSPF`) and rated-condition efficiencies, plus the
//! scoped Park et al. (2020) ductless variable-speed `CSPF` to U.S. `SEER`
//! bridge.
//!
//! The fixed-capacity conversion follows ISO 16358-1:2013 Clause 6.4: the
//! seasonal load and energy are summed over the 15-bin T1 temperature
//! distribution of Table 3 using the defined cooling load of Table 2 (zero
//! load at 20 C, 100 percent load at 35 C), the capacity/power temperature
//! ratios of Table 1 (1.077 and 0.914), and the cycling degradation
//! coefficient `C_D = 0.25` of 6.4.4. The ratio of `CSPF` to the rated `COP`
//! at 35 C is then a constant of the bin distribution, so a fixed-speed
//! `CSPF` converts to a 35 C `COP` (and therefore to a 35 C `EER`)
//! analytically.
//!
//! This module lives in `hares-physics` rather than `hares-equipment` so the
//! imperial `SEER`/`EER` conversion factor stays outside the SI-only
//! equipment simulation source.

use crate::constants::BTU_PER_HR_PER_W;

/// The ISO 16358-1:2013 Clause 6.4.4 default cycling degradation coefficient
/// `C_D` for fixed-capacity units.
pub const ISO16358_FSD_CD: f64 = 0.25;

/// The ISO 16358-1:2013 Table 1 default ratio of the 29 C full capacity to
/// the 35 C full capacity (`1.077`).
const ISO16358_FSD_CAPACITY_RATIO_29_35: f64 = 1.077;

/// The ISO 16358-1:2013 Table 1 default ratio of the 29 C full power input to
/// the 35 C full power input (`0.914`).
const ISO16358_FSD_POWER_RATIO_29_35: f64 = 0.914;

/// The T1 moderate-climate outdoor temperature bins of ISO 16358-1:2013
/// Table 3, as `(outdoor dry-bulb C, bin hours)`.
const ISO16358_T1_BINS: [(f64, f64); 15] = [
    (21.0, 100.0),
    (22.0, 139.0),
    (23.0, 165.0),
    (24.0, 196.0),
    (25.0, 210.0),
    (26.0, 215.0),
    (27.0, 210.0),
    (28.0, 181.0),
    (29.0, 150.0),
    (30.0, 120.0),
    (31.0, 75.0),
    (32.0, 35.0),
    (33.0, 11.0),
    (34.0, 6.0),
    (35.0, 4.0),
];

/// The outdoor temperature of zero defined cooling load
/// (ISO 16358-1:2013 Table 2 `t0`).
const ISO16358_LOAD_ZERO_C: f64 = 20.0;

/// The outdoor temperature of 100 percent defined cooling load
/// (ISO 16358-1:2013 Table 2 `t100`).
const ISO16358_LOAD_FULL_C: f64 = 35.0;

/// The total T1 reference bin hours of ISO 16358-1:2013 Table 3 (`1,817 h`),
/// used by the derivation tests.
#[cfg(test)]
const ISO16358_T1_TOTAL_HOURS: f64 = 1_817.0;

/// The T1 seasonal load numerator `sum_j (t_j - 20) * n_j`, in
/// `(C * h)`. Exact by construction of Table 3: `10,997`.
const fn t1_seasonal_load_numerator_raw() -> f64 {
    let mut sum = 0.0;
    let mut i = 0;
    while i < ISO16358_T1_BINS.len() {
        let (t, n) = ISO16358_T1_BINS[i];
        sum += (t - ISO16358_LOAD_ZERO_C) * n;
        i += 1;
    }
    sum
}

/// The T1 seasonal energy denominator: the numerator of Clause 6.4's energy
/// sum `sum_j (t_j - 20) * P(t_j) / (phi(t_j) * PLF(t_j)) * n_j` with the
/// load/capacity span factored out.
const fn t1_seasonal_energy_denominator_raw() -> f64 {
    let span = ISO16358_LOAD_FULL_C - ISO16358_LOAD_ZERO_C;
    let curve_span = ISO16358_LOAD_FULL_C - 29.0;
    let mut sum = 0.0;
    let mut i = 0;
    while i < ISO16358_T1_BINS.len() {
        let (t, n) = ISO16358_T1_BINS[i];
        let dt = ISO16358_LOAD_FULL_C - t;
        let capacity = 1.0 + (ISO16358_FSD_CAPACITY_RATIO_29_35 - 1.0) * dt / curve_span;
        let power = 1.0 + (ISO16358_FSD_POWER_RATIO_29_35 - 1.0) * dt / curve_span;
        let part_load_ratio = (t - ISO16358_LOAD_ZERO_C) / span / capacity;
        let part_load_factor = 1.0 - ISO16358_FSD_CD * (1.0 - part_load_ratio);
        sum += (t - ISO16358_LOAD_ZERO_C) * power / (capacity * part_load_factor) * n;
        i += 1;
    }
    sum
}

/// The fixed-speed `CSPF` to rated 35 C `COP` ratio (`alpha`), derived from
/// the ISO 16358-1:2013 Clause 6.4 bin summation.
pub const ISO16358_FSD_CSPF_TO_COP_35_RATIO: f64 =
    t1_seasonal_load_numerator_raw() / t1_seasonal_energy_denominator_raw();

/// The normalized T1 seasonal load numerator
/// `sum_j (t_j - 20) * n_j / (t100 - t0)`, exactly `10,997 / 15`, used by the
/// derivation tests.
#[cfg(test)]
#[must_use]
const fn iso16358_t1_seasonal_load_numerator() -> f64 {
    t1_seasonal_load_numerator_raw() / (ISO16358_LOAD_FULL_C - ISO16358_LOAD_ZERO_C)
}

/// The normalized T1 seasonal energy denominator
/// `sum_j (t_j - 20) * P(t_j) / (phi(t_j) * PLF(t_j)) * n_j / (t100 - t0)`,
/// used by the derivation tests.
#[cfg(test)]
#[must_use]
const fn iso16358_t1_seasonal_energy_denominator() -> f64 {
    t1_seasonal_energy_denominator_raw() / (ISO16358_LOAD_FULL_C - ISO16358_LOAD_ZERO_C)
}

/// Convert a fixed-speed `CSPF` (Wh/Wh) to the rated 35 C coefficient of
/// performance (`COP_35 = CSPF / alpha`).
#[must_use]
pub fn iso16358_fsd_cspf_to_cop_35(cspf: f64) -> f64 {
    cspf / ISO16358_FSD_CSPF_TO_COP_35_RATIO
}

/// Convert a fixed-speed `CSPF` to the rated 35 C energy input ratio
/// (`EIR_35 = 1 / COP_35 = alpha / CSPF`).
#[must_use]
pub fn iso16358_fsd_cspf_to_eir_35(cspf: f64) -> f64 {
    ISO16358_FSD_CSPF_TO_COP_35_RATIO / cspf
}

/// Convert a fixed-speed `CSPF` to the rated 35 C energy efficiency ratio in
/// Btu/Wh (`EER_35 = COP_35 * 3.412141633`).
#[must_use]
pub fn iso16358_fsd_cspf_to_eer_35(cspf: f64) -> f64 {
    iso16358_fsd_cspf_to_cop_35(cspf) * BTU_PER_HR_PER_W
}

/// Park et al. (2020) Table B1 alternative linear fit slope for the
/// `Y = U.S. SEER`, `X = ISO CSPF` row (`1.039`).
const PARK_2020_DUCTLESS_VSD_SEER_SI_SLOPE: f64 = 1.039;

/// Park et al. (2020) Table B1 alternative linear fit intercept for the
/// `Y = U.S. SEER`, `X = ISO CSPF` row (`-0.088`).
const PARK_2020_DUCTLESS_VSD_SEER_SI_INTERCEPT: f64 = -0.088;

/// Park et al. (2020) Table 4 U.S. `SEER` market-envelope lower bound
/// (Wh/Wh).
pub const PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI: f64 = 4.10;

/// Park et al. (2020) Table 4 U.S. `SEER` market-envelope upper bound
/// (Wh/Wh).
pub const PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI: f64 = 12.31;

/// The Park et al. (2020) Table B1 alternative linear `CSPF` to U.S. `SEER`
/// fit in SI units (`SEER_SI = 1.039 * CSPF - 0.088`).
#[must_use]
pub fn park_2020_ductless_vsd_cspf_to_seer_si(cspf: f64) -> f64 {
    PARK_2020_DUCTLESS_VSD_SEER_SI_SLOPE * cspf + PARK_2020_DUCTLESS_VSD_SEER_SI_INTERCEPT
}

/// The Park et al. (2020) Table B1 alternative linear `CSPF` to U.S. `SEER`
/// fit in Btu/Wh (`SEER_IP = SEER_SI * 3.412141633`).
#[must_use]
pub fn park_2020_ductless_vsd_cspf_to_seer_ip(cspf: f64) -> f64 {
    park_2020_ductless_vsd_cspf_to_seer_si(cspf) * BTU_PER_HR_PER_W
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The T1 reference distribution is the 15-bin, 1,817-hour table of
    /// ISO 16358-1:2013 Table 3.
    #[test]
    fn t1_bin_hours_sum_to_the_reference_total() {
        let total: f64 = ISO16358_T1_BINS.iter().map(|(_, hours)| hours).sum();
        assert_eq!(total, ISO16358_T1_TOTAL_HOURS);
        assert_eq!(ISO16358_T1_BINS.len(), 15);
    }

    /// The load numerator is exactly `10,997 / 15`: the Table 3 bins satisfy
    /// `sum_j (t_j - 20) * n_j = 10,997`.
    #[test]
    fn t1_load_numerator_is_the_exact_analytical_value() {
        let raw: f64 = ISO16358_T1_BINS.iter().map(|(t, n)| (t - 20.0) * n).sum();
        assert_eq!(raw, 10_997.0);
        assert_eq!(iso16358_t1_seasonal_load_numerator(), 10_997.0 / 15.0);
    }

    /// The energy denominator reproduces the Clause 6.4 bin summation,
    /// `690.3964247069783148`, and the ratio is the published `alpha`.
    #[test]
    fn t1_energy_denominator_and_alpha_match_the_derivation() {
        let denominator = iso16358_t1_seasonal_energy_denominator();
        assert!(
            (denominator - 690.396_424_706_978_3).abs() < 1e-9,
            "energy denominator {denominator} is not the Clause 6.4 value"
        );
        assert_eq!(ISO16358_FSD_CSPF_TO_COP_35_RATIO, 1.061_901_984_275_908_8);
        assert_eq!(
            ISO16358_FSD_CSPF_TO_COP_35_RATIO,
            iso16358_t1_seasonal_load_numerator() / denominator
        );
    }

    /// `COP_35` and `EIR_35` are reciprocals, and `EER_35` is `COP_35` in
    /// Btu/Wh.
    #[test]
    fn cspf_conversions_are_reciprocal() {
        for cspf in [3.0, 5.0, 7.5, 12.0] {
            let cop = iso16358_fsd_cspf_to_cop_35(cspf);
            let eir = iso16358_fsd_cspf_to_eir_35(cspf);
            assert!((cop * eir - 1.0).abs() < 1e-12, "cop {cop} eir {eir}");
            let eer = iso16358_fsd_cspf_to_eer_35(cspf);
            assert!((eer - cop * BTU_PER_HR_PER_W).abs() < 1e-12);
        }
    }

    /// The Park bridge reproduces Table B1's `Y = U.S. SEER`, `X = ISO CSPF`
    /// row, including the worked `CSPF = 5.00 -> 5.107` example.
    #[test]
    fn park_bridge_matches_table_b1() {
        let seer_si = park_2020_ductless_vsd_cspf_to_seer_si(5.0);
        assert!((seer_si - 5.107).abs() < 1e-12, "seer_si {seer_si}");
        let seer_ip = park_2020_ductless_vsd_cspf_to_seer_ip(5.0);
        assert!((seer_ip - 5.107 * BTU_PER_HR_PER_W).abs() < 1e-12);
    }

    /// The market envelope is an ordered interval.
    #[test]
    fn park_market_envelope_is_ordered() {
        const {
            assert!(PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI < PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI);
        }
    }
}
