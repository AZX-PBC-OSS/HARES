//! Default biquadratic performance curves for standalone dehumidifiers.
//!
//! The dehumidifier init path installs these defaults for every standalone
//! unit; the pre-init identity placeholder never participates in a step.
//!
//! The coefficients are the generic dehumidifier performance map OpenStudio-HPXML
//! applies to a standalone `ZoneHVAC:Dehumidifier:DX` unit
//! (`HPXMLtoOpenStudio/resources/hvac.rb`, the `w_coeff` / `ef_coeff` constants),
//! from Winkler, Christensen, and Tomerlin (2011), NREL/TP-5500-52791, Table 10.
//! The runtime evaluates them raw across the full `[-100, 100] C` numerical
//! envelope the curve declares, unlike the previous EnergyPlus example curve
//! that was calibrated on a narrow `[21.0, 32.22] C` band and extrapolated: the
//! rated capacity and energy factor are multiplied directly by the raw curve
//! output, matching EnergyPlus `ZoneDehumidifier.cc` and OpenStudio-HPXML. The
//! envelope is a numerical bound, not an empirical validation claim beyond
//! Winkler's lab matrix.
//!
//! OpenStudio-HPXML encodes relative humidity as *percent* (0 to 100) in its
//! biquadratic curves. HARES encodes relative humidity as a *fraction* (0 to 1).
//! The constants below are the upstream percent-RH coefficients scaled so that
//! `f(T, rh_fraction)` = `f_hpxml(T, rh_fraction * 100)` for all (T, rh) in the
//! domain: a, b, c are unchanged; d *= 100; e *= 10000; f *= 100.
//!
//! Rated conditions per AHAM DH-1-2008 / 10 CFR 430 Appendix X1: 80 F (26.666...
//! C) dry-bulb and 60 % RH. The rated-temperature constant uses 80 F exactly for
//! numerical symmetry in test assertions.

/// Default water-removal biquadratic curve coefficients, from OpenStudio-HPXML
/// `hvac.rb` (Winkler et al. 2011, NREL/TP-5500-52791, Table 10), adapted from
/// RH-percent to RH-fraction.
///
/// Original OpenStudio-HPXML coefficients (RH in %):
///   [-1.162525707, 0.02271469, -0.000113208,
///    0.021110538, -0.0000693034, 0.000378843]
pub(super) const DEFAULT_WATER_REMOVAL_CURVE: [f64; 6] = [
    -1.162_525_707,
    0.022_714_69,
    -0.000_113_208,
    2.111_053_8,
    -0.693_034,
    0.037_884_3,
];

/// Default energy-factor biquadratic curve coefficients, from OpenStudio-HPXML
/// `hvac.rb` (Winkler et al. 2011, NREL/TP-5500-52791, Table 10), adapted from
/// RH-percent to RH-fraction.
///
/// Original OpenStudio-HPXML coefficients (RH in %):
///   [-1.902154518, 0.063466565, -0.000622839,
///    0.039540407, -0.000125637, -0.000176722]
pub(super) const DEFAULT_ENERGY_FACTOR_CURVE: [f64; 6] = [
    -1.902_154_518,
    0.063_466_565,
    -0.000_622_839,
    3.954_040_7,
    -1.256_37,
    -0.017_672_2,
];

/// Default part-load factor cubic coefficients `[C0, C1, C2, C3]`, from
/// OpenStudio-HPXML `hvac.rb` (`pl_coeff = [0.90, 0.10, 0.0]`). PLF rises
/// linearly from 0.90 at zero load to 1.0 at full load, modelling the cyclic
/// efficiency loss of a single-speed dehumidifier (Winkler et al. 2014,
/// NREL/TP-5500-61076).
pub(super) const DEFAULT_PLF_CURVE_COEFFS: [f64; 4] = [0.90, 0.10, 0.0, 0.0];

/// Lower clamp for the part-load factor, matching OpenStudio-HPXML's
/// `DXDH-PLF-fPLR` curve `min_y = 0.7` (`hvac.rb`).
pub(super) const DEFAULT_PLF_MIN: f64 = 0.7;

/// Upper clamp for the part-load factor, matching OpenStudio-HPXML's
/// `DXDH-PLF-fPLR` curve `max_y = 1.0` (`hvac.rb`).
pub(super) const DEFAULT_PLF_MAX: f64 = 1.0;

/// Default minimum inlet-air temperature for compressor operation, set by
/// OpenStudio-HPXML `apply_dehumidifiers`. The limit is inclusive; an explicit
/// null config value disables it.
pub(super) const DEFAULT_MIN_OPERATING_TEMP_C: f64 = 10.0;

/// Default maximum inlet-air temperature for compressor operation, set by
/// OpenStudio-HPXML `apply_dehumidifiers`. The limit is inclusive; an explicit
/// null config value disables it.
pub(super) const DEFAULT_MAX_OPERATING_TEMP_C: f64 = 40.0;

/// Dry-bulb input bounds for the default curves. OpenStudio-HPXML declares
/// `min_x = -100, max_x = 100` for both curves (`hvac.rb`); these are numerical
/// envelope bounds, not an empirical validation claim. The compressor operating
/// lockout (`DEFAULT_MIN_OPERATING_TEMP_C` / `DEFAULT_MAX_OPERATING_TEMP_C`)
/// keeps the curve inside the physically meaningful range at runtime.
pub(super) const DEFAULT_CURVE_DB_BOUNDS_C: (f64, f64) = (-100.0, 100.0);

/// Relative-humidity input bounds for the default curves, as a physical
/// fraction. OpenStudio-HPXML declares `min_y = -100, max_y = 100` on its
/// percent-RH axis; HARES clamps the fraction to `[0, 1]`.
pub(super) const DEFAULT_CURVE_RH_BOUNDS: (f64, f64) = (0.0, 1.0);

/// Relative humidity at the AHAM DH-1 / 10 CFR 430 Appendix X1 rated and
/// integrated-energy-factor test conditions: 60 % as a physical fraction.
pub(super) const RATED_RH: f64 = 0.60;

/// Dry-bulb temperature at the 10 CFR 430 Appendix X1 portable dehumidifier
/// integrated-energy-factor test condition: 65 F = 18.333... C.
pub(super) const IEF_PORTABLE_RATING_DB_C: f64 = (65.0 - 32.0) * 5.0 / 9.0;

/// Dry-bulb temperature at the 10 CFR 430 Appendix X1 whole-home dehumidifier
/// integrated-energy-factor test condition: 73 F = 22.777... C.
pub(super) const IEF_WHOLE_HOME_RATING_DB_C: f64 = (73.0 - 32.0) * 5.0 / 9.0;

/// Dry-bulb temperature at the AHAM DH-1 rated condition: 80 F = 26.666... C.
#[cfg(test)]
const RATED_DB_C: f64 = (80.0 - 32.0) * 5.0 / 9.0;

#[cfg(test)]
mod tests {
    use hares_physics::biquadratic::biquadratic;

    use super::*;

    /// The upstream OpenStudio-HPXML coefficients, on the RH-percent axis, kept
    /// here so the RH-fraction transform is verified against the published
    /// source rather than against itself.
    const WATER_REMOVAL_CURVE_RH_PERCENT: [f64; 6] = [
        -1.162_525_707,
        0.022_714_69,
        -0.000_113_208,
        0.021_110_538,
        -0.000_069_303_4,
        0.000_378_843,
    ];
    const ENERGY_FACTOR_CURVE_RH_PERCENT: [f64; 6] = [
        -1.902_154_518,
        0.063_466_565,
        -0.000_622_839,
        0.039_540_407,
        -0.000_125_637,
        -0.000_176_722,
    ];

    fn water_removal(temp_c: f64, rh_fraction: f64) -> f64 {
        biquadratic(&DEFAULT_WATER_REMOVAL_CURVE, temp_c, rh_fraction)
    }

    fn energy_factor(temp_c: f64, rh_fraction: f64) -> f64 {
        biquadratic(&DEFAULT_ENERGY_FACTOR_CURVE, temp_c, rh_fraction)
    }

    /// Raw Winkler (2011) curve outputs at the plan's reference points. The
    /// expected values are independent primary-source evaluations, so a change
    /// to a coefficient fails here with the exact drift.
    #[test]
    fn raw_winkler_curves_match_the_reference_values() {
        let cases: &[(&str, f64, f64, f64, f64)] = &[
            (
                "80 F / 60 %",
                RATED_DB_C,
                RATED_RH,
                0.985_984_733_000,
                0.984_755_502_000,
            ),
            (
                "65 F / 60 %",
                18.333_333_333_333_332,
                RATED_RH,
                0.649_727_149_667,
                0.777_793_085_333,
            ),
            (
                "73 F / 60 %",
                22.777_777_777_777_78,
                RATED_RH,
                0.831_021_208_926,
                0.898_938_159_407,
            ),
            (
                "26.7 C / 60 %",
                26.7,
                RATED_RH,
                0.987_298_190_880,
                0.985_409_648_790,
            ),
            (
                "18.3 C / 60 %",
                18.3,
                RATED_RH,
                0.648_350_546_880,
                0.776_791_532_790,
            ),
            (
                "10 C / 50 %",
                10.0,
                0.50,
                0.124_990_293_000,
                0.244_794_082_000,
            ),
            (
                "10 C / 60 %",
                10.0,
                RATED_RH,
                0.297_746_233_000,
                0.484_325_252_000,
            ),
            (
                "21.1 C / 50 %",
                21.1,
                0.50,
                0.548_300_683_320,
                0.636_181_992_310,
            ),
            (
                "30 C / 80 %",
                30.0,
                0.80,
                1.571_552_273_000,
                1.376_310_292_000,
            ),
            (
                "35 C / 20 %",
                35.0,
                0.20,
                0.153_488_143_000,
                0.173_045_422_000,
            ),
            (
                "40 C / 100 %",
                40.0,
                1.00,
                2.498_320_893_000,
                1.630_748_382_000,
            ),
        ];

        for &(label, temp_c, rh, wr_expected, ef_expected) in cases {
            let wr = water_removal(temp_c, rh);
            let ef = energy_factor(temp_c, rh);
            assert!(
                (wr - wr_expected).abs() < 1e-12,
                "{label}: water removal = {wr}, expected {wr_expected}"
            );
            assert!(
                (ef - ef_expected).abs() < 1e-12,
                "{label}: energy factor = {ef}, expected {ef_expected}"
            );
        }
    }

    /// The RH-fraction coefficients must reproduce the upstream RH-percent
    /// curve exactly (to floating-point rounding) across a dense grid of the
    /// declared envelope, proving the `d' = 100 d`, `e' = 10000 e`, `f' = 100 f`
    /// transform.
    #[test]
    fn percent_rh_coefficients_agree_with_fraction_coefficients() {
        let mut temp_c = -100.0;
        while temp_c <= 100.0 {
            let mut rh = 0.0;
            while rh <= 1.0 {
                let wr_pct = biquadratic(&WATER_REMOVAL_CURVE_RH_PERCENT, temp_c, rh * 100.0);
                let ef_pct = biquadratic(&ENERGY_FACTOR_CURVE_RH_PERCENT, temp_c, rh * 100.0);
                assert!(
                    (wr_pct - water_removal(temp_c, rh)).abs() < 1e-12,
                    "water removal mismatch at T={temp_c} rh={rh}"
                );
                assert!(
                    (ef_pct - energy_factor(temp_c, rh)).abs() < 1e-12,
                    "energy factor mismatch at T={temp_c} rh={rh}"
                );
                rh += 0.05;
            }
            temp_c += 5.0;
        }
    }

    /// The default PLF curve is the OpenStudio-HPXML linear form
    /// `PLF = 0.90 + 0.10 * PLR`, clamped to `[0.7, 1.0]`.
    #[test]
    fn default_plf_curve_matches_the_hpxml_linear_form() {
        assert_eq!(DEFAULT_PLF_CURVE_COEFFS, [0.90, 0.10, 0.0, 0.0]);
        assert_eq!(DEFAULT_PLF_MIN, 0.7);
        assert_eq!(DEFAULT_PLF_MAX, 1.0);
        for (plr, expected) in [(0.0, 0.90), (0.1, 0.91), (0.5, 0.95), (1.0, 1.0)] {
            let plf = hares_physics::biquadratic::cubic(&DEFAULT_PLF_CURVE_COEFFS, plr)
                .clamp(DEFAULT_PLF_MIN, DEFAULT_PLF_MAX);
            assert!(
                (plf - expected).abs() < 1e-12,
                "PLF at PLR={plr} = {plf}, expected {expected}"
            );
        }
    }

    /// The default curve bounds are the upstream numerical envelope and the
    /// physical RH fraction range.
    #[test]
    fn default_curve_bounds_match_the_upstream_envelope() {
        assert_eq!(DEFAULT_CURVE_DB_BOUNDS_C, (-100.0, 100.0));
        assert_eq!(DEFAULT_CURVE_RH_BOUNDS, (0.0, 1.0));
    }
}
