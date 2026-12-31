//! ISO 15099 interior natural-convection coefficient for fenestration.
//!
//! EnergyPlus selects the ISO 15099 section 8.3.2.2 correlation for glazing
//! interior convection in place of TARP (`CalcISO15099WindowIntConvCoeff`,
//! `WindowManager.cc:3362-3376`). HARES' simple-window decomposition bakes a
//! constant interior convection film into the glass node; the dynamic
//! projection needs the same correlation evaluated at the solved glass and
//! zone-air temperatures, the site pressure, and the solved zone humidity.

use crate::air_properties::moist_air_density_kg_m3;
use crate::constants::{
    CELSIUS_TO_KELVIN, CP_DRY_AIR_KJ_KG_K, CP_WATER_VAPOUR_KJ_KG_K, DRY_AIR_GAS_CONSTANT_J_KG_K,
    HUMIDITY_DENSITY_CORRECTION, KJ_TO_J, MIN_HUMIDITY_RATIO_DENSITY,
};

/// Lowest allowed interior convection coefficient [W/(m^2*K)], matching
/// EnergyPlus `LowHConvLimit` and the simple-window film floor.
pub const ISO15099_LOW_H_CONV_LIMIT_W_M2_K: f64 = 0.1;

const GRAVITY_M_S2: f64 = 9.81;
const MIN_WINDOW_PRESSURE_PA: f64 = 0.0;

/// Precomputed orientation constants for one window's ISO 15099 interior
/// convection correlation: the height and the two tilt branches (surface
/// cooler or warmer than the air) so the per-step evaluation performs no
/// angle transcendental or critical-Rayleigh exponentiation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowInteriorConvectionPrepared {
    height_m: f64,
    geometry_valid: bool,
    cooler: TiltBranch,
    warmer: TiltBranch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TiltKind {
    LowTilt,
    Vertical,
    Steep,
    Downward,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TiltBranch {
    sine_tilt: f64,
    rayleigh_critical: f64,
    vertical_critical_nusselt: f64,
    steep_low_nusselt: f64,
    steep_high_nusselt: f64,
    downward_max_nusselt: f64,
    kind: TiltKind,
}

impl WindowInteriorConvectionPrepared {
    /// Precompute the two orientation branches for a window with the given
    /// height and interior-face tilt (HPXML convention: 0 horizontal
    /// ceiling/skylight, 90 vertical wall/window, 180 floor).
    #[must_use]
    pub fn new(height_m: f64, tilt_deg: f64) -> Self {
        let geometry_valid = height_m.is_finite() && height_m > 0.0 && tilt_deg.is_finite();
        Self {
            height_m,
            geometry_valid,
            cooler: TiltBranch::new(tilt_deg),
            warmer: TiltBranch::new(180.0 - tilt_deg),
        }
    }

    /// ISO 15099 section 8.3.2.2 interior natural-convection coefficient
    /// [W/(m^2*K)] for the given glass and zone-air temperatures.
    #[inline]
    #[must_use]
    pub fn h_w_m2_k(
        &self,
        surface_temp_c: f64,
        air_temp_c: f64,
        pressure_pa: f64,
        humidity_ratio: f64,
    ) -> f64 {
        self.evaluate::<false, false>(
            surface_temp_c,
            air_temp_c,
            pressure_pa,
            humidity_ratio,
            0.0,
            0.0,
        )
        .0
    }

    /// ISO 15099 section 8.3.2.2 interior natural-convection coefficient and
    /// its analytic partial derivatives with respect to the glass and
    /// zone-air temperatures [W/(m^2*K^2)].
    ///
    /// The derivatives differentiate the same correlation the value uses and
    /// return zero where the value clamps to
    /// [`ISO15099_LOW_H_CONV_LIMIT_W_M2_K`] or the domain guard fires.
    #[inline]
    #[must_use]
    pub fn h_and_derivatives_w_m2_k(
        &self,
        surface_temp_c: f64,
        air_temp_c: f64,
        pressure_pa: f64,
        humidity_ratio: f64,
    ) -> (f64, f64, f64) {
        self.evaluate::<true, false>(
            surface_temp_c,
            air_temp_c,
            pressure_pa,
            humidity_ratio,
            0.0,
            0.0,
        )
    }

    #[inline]
    #[must_use]
    pub fn runtime_constants(humidity_ratio: f64) -> (f64, f64) {
        let w_eff = humidity_ratio.max(MIN_HUMIDITY_RATIO_DENSITY);
        let humidity_factor = 1.0 + HUMIDITY_DENSITY_CORRECTION * w_eff;
        let specific_heat =
            (CP_DRY_AIR_KJ_KG_K + humidity_ratio * CP_WATER_VAPOUR_KJ_KG_K) * KJ_TO_J;
        (specific_heat, humidity_factor)
    }

    #[inline]
    #[must_use]
    pub fn h_w_m2_k_prepared(
        &self,
        surface_temp_c: f64,
        air_temp_c: f64,
        pressure_pa: f64,
        humidity_ratio: f64,
        specific_heat: f64,
        humidity_factor: f64,
    ) -> f64 {
        self.evaluate::<false, true>(
            surface_temp_c,
            air_temp_c,
            pressure_pa,
            humidity_ratio,
            specific_heat,
            humidity_factor,
        )
        .0
    }

    #[inline]
    #[must_use]
    pub fn h_and_derivatives_w_m2_k_prepared(
        &self,
        surface_temp_c: f64,
        air_temp_c: f64,
        pressure_pa: f64,
        humidity_ratio: f64,
        specific_heat: f64,
        humidity_factor: f64,
    ) -> (f64, f64, f64) {
        self.evaluate::<true, true>(
            surface_temp_c,
            air_temp_c,
            pressure_pa,
            humidity_ratio,
            specific_heat,
            humidity_factor,
        )
    }

    #[inline(always)]
    fn evaluate<const WITH_DERIVATIVES: bool, const ENV_VALIDATED: bool>(
        &self,
        surface_temp_c: f64,
        air_temp_c: f64,
        pressure_pa: f64,
        humidity_ratio: f64,
        prepared_specific_heat: f64,
        prepared_humidity_factor: f64,
    ) -> (f64, f64, f64) {
        let low = ISO15099_LOW_H_CONV_LIMIT_W_M2_K;
        let surface_k = surface_temp_c + CELSIUS_TO_KELVIN;
        let air_k = air_temp_c + CELSIUS_TO_KELVIN;
        let geometry_ok = (180.0..=450.0).contains(&surface_k)
            && (200.0..=400.0).contains(&air_k)
            && (ENV_VALIDATED || self.geometry_valid);
        let env_ok = ENV_VALIDATED
            || (pressure_pa.is_finite()
                && pressure_pa > MIN_WINDOW_PRESSURE_PA
                && humidity_ratio.is_finite()
                && humidity_ratio >= 0.0);
        if !(geometry_ok && env_ok) {
            return (low, 0.0, 0.0);
        }
        let delta_t = surface_temp_c - air_temp_c;
        let film_k = air_k + 0.25 * delta_t;
        let film_c = film_k - CELSIUS_TO_KELVIN;
        let density_temp_k = film_c + CELSIUS_TO_KELVIN;
        let density = if ENV_VALIDATED {
            pressure_pa / (DRY_AIR_GAS_CONSTANT_J_KG_K * density_temp_k * prepared_humidity_factor)
        } else {
            moist_air_density_kg_m3(pressure_pa, film_c, humidity_ratio)
        };
        let conductivity = 2.873e-3 + 7.76e-5 * film_k;
        let viscosity = 3.723e-6 + 4.94e-8 * film_k;
        let specific_heat = if ENV_VALIDATED {
            prepared_specific_heat
        } else {
            (CP_DRY_AIR_KJ_KG_K + humidity_ratio * CP_WATER_VAPOUR_KJ_KG_K) * KJ_TO_J
        };
        let branch = if delta_t > 0.0 {
            &self.warmer
        } else {
            &self.cooler
        };
        let rayleigh = density
            * density
            * self.height_m
            * self.height_m
            * self.height_m
            * GRAVITY_M_S2
            * specific_heat
            * delta_t.abs()
            / (film_k * viscosity * conductivity);

        let nusselt = branch.nusselt(rayleigh);
        let coefficient = nusselt * conductivity / self.height_m;
        if !(coefficient > 0.0 && coefficient < f64::INFINITY) {
            return (low, 0.0, 0.0);
        }
        if coefficient <= low {
            return (low, 0.0, 0.0);
        }
        let value = coefficient;
        if !WITH_DERIVATIVES || delta_t == 0.0 || rayleigh == 0.0 || density_temp_k <= 0.0 {
            return (value, 0.0, 0.0);
        }
        let d_nusselt_d_rayleigh = branch.nusselt_derivative_wrt_rayleigh(rayleigh, nusselt);
        let d_log_rayleigh_d_film = 2.0 * (-1.0 / density_temp_k)
            - 1.0 / film_k
            - 4.94e-8 / viscosity
            - 7.76e-5 / conductivity;
        let d_log_rayleigh_d_surface = d_log_rayleigh_d_film * 0.25 + 1.0 / delta_t;
        let d_log_rayleigh_d_air = d_log_rayleigh_d_film * 0.75 - 1.0 / delta_t;
        let d_rayleigh_d_surface = rayleigh * d_log_rayleigh_d_surface;
        let d_rayleigh_d_air = rayleigh * d_log_rayleigh_d_air;
        let d_conductivity_d_film = 7.76e-5;
        let height = self.height_m;
        let dh_d_surface = (d_nusselt_d_rayleigh * d_rayleigh_d_surface * conductivity
            + nusselt * d_conductivity_d_film * 0.25)
            / height;
        let dh_d_air = (d_nusselt_d_rayleigh * d_rayleigh_d_air * conductivity
            + nusselt * d_conductivity_d_film * 0.75)
            / height;
        if dh_d_surface.is_finite() && dh_d_air.is_finite() {
            (value, dh_d_surface, dh_d_air)
        } else {
            (value, 0.0, 0.0)
        }
    }
}

impl TiltBranch {
    fn new(tilt_deg: f64) -> Self {
        let sine_tilt = libm::sin(tilt_deg.to_radians()).abs().max(1.0e-12);
        let rayleigh_critical = 2.5e5 * libm::pow(libm::exp(0.72 * tilt_deg) / sine_tilt, 0.2);
        let vertical_critical_nusselt =
            0.56 * libm::sqrt(libm::sqrt(rayleigh_critical * sine_tilt));
        let steep_low_nusselt = 0.56 * libm::pow(1.0e5, 0.25);
        let steep_high_nusselt = 0.56 * libm::pow(1.0e11, 0.25);
        let downward_max_nusselt = 0.58 * libm::pow(1.0e11, 0.2);
        let kind = if (0.0..15.0).contains(&tilt_deg) {
            TiltKind::LowTilt
        } else if (15.0..=90.0).contains(&tilt_deg) {
            TiltKind::Vertical
        } else if (90.0..=179.0).contains(&tilt_deg) {
            TiltKind::Steep
        } else if (179.0..=180.0).contains(&tilt_deg) {
            TiltKind::Downward
        } else {
            TiltKind::Invalid
        };
        Self {
            sine_tilt,
            rayleigh_critical,
            vertical_critical_nusselt,
            steep_low_nusselt,
            steep_high_nusselt,
            downward_max_nusselt,
            kind,
        }
    }

    #[inline(always)]
    fn nusselt(&self, rayleigh: f64) -> f64 {
        match self.kind {
            TiltKind::LowTilt => 0.13 * libm::cbrt(rayleigh),
            TiltKind::Vertical => {
                if rayleigh <= self.rayleigh_critical {
                    0.56 * libm::sqrt(libm::sqrt(rayleigh * self.sine_tilt))
                } else {
                    0.13 * (libm::cbrt(rayleigh) - libm::cbrt(self.rayleigh_critical))
                        + self.vertical_critical_nusselt
                }
            }
            TiltKind::Steep => {
                let x = rayleigh * self.sine_tilt;
                if x < 1.0e5 {
                    self.steep_low_nusselt
                } else if x >= 1.0e11 {
                    self.steep_high_nusselt
                } else {
                    0.56 * libm::sqrt(libm::sqrt(x))
                }
            }
            TiltKind::Downward => {
                if rayleigh > 1.0e11 {
                    self.downward_max_nusselt
                } else {
                    0.58 * libm::pow(rayleigh, 0.2)
                }
            }
            TiltKind::Invalid => ISO15099_LOW_H_CONV_LIMIT_W_M2_K,
        }
    }

    #[inline(always)]
    fn nusselt_derivative_wrt_rayleigh(&self, rayleigh: f64, nusselt: f64) -> f64 {
        if rayleigh <= 0.0 {
            return 0.0;
        }
        match self.kind {
            TiltKind::LowTilt => nusselt / (3.0 * rayleigh),
            TiltKind::Vertical => {
                if rayleigh <= self.rayleigh_critical {
                    nusselt / (4.0 * rayleigh)
                } else {
                    0.13 * libm::cbrt(rayleigh) / (3.0 * rayleigh)
                }
            }
            TiltKind::Steep => {
                let x = rayleigh * self.sine_tilt;
                if !(1.0e5..1.0e11).contains(&x) {
                    0.0
                } else {
                    nusselt / (4.0 * rayleigh)
                }
            }
            TiltKind::Downward => {
                if rayleigh > 1.0e11 {
                    0.0
                } else {
                    nusselt / (5.0 * rayleigh)
                }
            }
            TiltKind::Invalid => 0.0,
        }
    }
}

/// ISO 15099 section 8.3.2.2 natural-convection coefficient on the room side
/// of a fenestration surface [W/(m^2*K)].
///
/// Mirrors EnergyPlus `CalcISO15099WindowIntConvCoeff`: the film temperature
/// is `T_air + 0.25 * (T_surface - T_air)`, moist-air density comes from the
/// shared ASHRAE dry-air-basis helper, the moist-air specific heat is the
/// dry-air and water-vapour mixture, and the Rayleigh number uses the window
/// height as its characteristic length. A temperature outside the correlation
/// domain, non-physical geometry, non-positive pressure, or a negative or
/// non-finite humidity ratio returns the low limit rather than a non-finite or
/// negative coefficient.
#[must_use]
pub fn iso15099_window_interior_convection_w_m2_k(
    surface_temp_c: f64,
    air_temp_c: f64,
    height_m: f64,
    tilt_deg: f64,
    pressure_pa: f64,
    humidity_ratio: f64,
) -> f64 {
    WindowInteriorConvectionPrepared::new(height_m, tilt_deg).h_w_m2_k(
        surface_temp_c,
        air_temp_c,
        pressure_pa,
        humidity_ratio,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::air_properties::standard_pressure_pa;

    const DENVER_PRESSURE_PA: f64 = 83_011.13;

    #[test]
    fn vertical_window_uses_the_laminar_quarter_root_branch() {
        // Cool glass in a warm room: tilt stays 90 deg and the laminar
        // vertical branch 0.56 * (Ra * sin(tilt))^(1/4) applies.
        let h = iso15099_window_interior_convection_w_m2_k(
            -4.437,
            1.2467,
            2.0,
            90.0,
            DENVER_PRESSURE_PA,
            0.008,
        );
        // Hand evaluation of the same formula with the shared moist-air
        // helpers; the coefficient sits just below the E+ 25.1 window
        // diagnostic 1.7443 W/m2-K at this state.
        let expected = 1.7355935561818612;
        assert!(
            (h - expected).abs() < 1e-9,
            "vertical branch: got {h}, expected {expected}"
        );
        assert!(h > ISO15099_LOW_H_CONV_LIMIT_W_M2_K);
    }

    #[test]
    fn warmer_glass_flips_tilt_to_the_heated_surface_branch() {
        // A sun-warmed glass surface (surface > air) uses 180 - tilt; for a
        // vertical window this stays 90, so the difference from the cool case
        // is only the absolute delta-T and film temperature.
        let warm =
            iso15099_window_interior_convection_w_m2_k(40.0, 30.0, 1.2192, 90.0, 101_325.0, 0.008);
        let cool =
            iso15099_window_interior_convection_w_m2_k(20.0, 30.0, 1.2192, 90.0, 101_325.0, 0.008);
        assert!(warm.is_finite() && warm > 0.0);
        assert!(cool.is_finite() && cool > 0.0);
        // Both sides of the static film must be reachable so the dynamic
        // correction is bidirectionally active.
        assert!(warm > 1.0, "warm glass convection {warm}");
        assert!(cool > 1.0, "cool glass convection {cool}");
    }

    #[test]
    fn horizontal_heated_and_cooled_orientations_use_their_own_branches() {
        // A horizontal ceiling-facing surface (tilt 0) heated above the air
        // flips to tilt 180 (downward-facing hot surface, 0.58 Ra^1/5).
        let ceiling_warm =
            iso15099_window_interior_convection_w_m2_k(35.0, 25.0, 1.0, 0.0, 101_325.0, 0.008);
        expect_iso_branch(ceiling_warm);
        // The same surface cooled below the air stays tilt 0 (0.13 Ra^1/3).
        let ceiling_cool =
            iso15099_window_interior_convection_w_m2_k(15.0, 25.0, 1.0, 0.0, 101_325.0, 0.008);
        expect_iso_branch(ceiling_cool);
        // A warm downward-facing surface uses the gentle 0.58*Ra^(1/5)
        // branch while a cooled upward-facing surface uses 0.13*Ra^(1/3);
        // both remain well above the low limit and differ measurably.
        assert!((ceiling_warm - ceiling_cool).abs() > 0.05);
    }

    fn expect_iso_branch(value: f64) {
        assert!(
            value.is_finite(),
            "non-finite ISO 15099 coefficient {value}"
        );
        assert!(value >= ISO15099_LOW_H_CONV_LIMIT_W_M2_K);
    }

    #[test]
    fn humidity_ratio_lowers_the_rayleigh_number_and_coefficient() {
        let dry =
            iso15099_window_interior_convection_w_m2_k(30.0, 20.0, 1.2192, 90.0, 101_325.0, 0.0);
        let humid =
            iso15099_window_interior_convection_w_m2_k(30.0, 20.0, 1.2192, 90.0, 101_325.0, 0.020);
        assert!(dry.is_finite() && humid.is_finite());
        // The moist-air density correction (1 + 1.60786 W) reduces density
        // faster than the mixture specific heat rises, so Ra falls slightly
        // with humidity; the coefficient must respond in the same direction.
        assert!(
            humid < dry,
            "moist-air density must reduce Ra and h: dry={dry}, humid={humid}"
        );
        let difference = dry - humid;
        assert!(
            difference > 0.005 * dry && difference < 0.1 * dry,
            "humidity response must be measurable and physical, got {difference}"
        );
    }

    #[test]
    fn isothermal_window_transfers_no_heat_and_returns_a_finite_coefficient() {
        let h =
            iso15099_window_interior_convection_w_m2_k(21.0, 21.0, 1.2192, 90.0, 101_325.0, 0.008);
        expect_iso_branch(h);
        // delta-T = 0 gives Ra = 0; the vertical laminar branch returns 0,
        // and the low-film clamp lifts it to the EnergyPlus limit.
        assert_eq!(h, ISO15099_LOW_H_CONV_LIMIT_W_M2_K);
        let transfer = (h - h) * 5.0 * (21.0 - 21.0);
        assert_eq!(transfer, 0.0);
    }

    #[test]
    fn out_of_domain_temperatures_and_degenerate_geometry_clamp_to_the_limit() {
        for (surface, air, height, tilt, pressure) in [
            (f64::NAN, 20.0, 1.2, 90.0, 101_325.0),
            (20.0, 20.0, 0.0, 90.0, 101_325.0),
            (20.0, 20.0, -1.0, 90.0, 101_325.0),
            (20.0, 20.0, 1.2, 90.0, 0.0),
            (f64::INFINITY, 20.0, 1.2, 90.0, 101_325.0),
        ] {
            assert_eq!(
                iso15099_window_interior_convection_w_m2_k(
                    surface, air, height, tilt, pressure, 0.008
                ),
                ISO15099_LOW_H_CONV_LIMIT_W_M2_K,
                "state ({surface}, {air}, {height}, {tilt}, {pressure}) must fail safely"
            );
        }
        let cold =
            iso15099_window_interior_convection_w_m2_k(-144.0, 20.0, 1.2, 90.0, 101_325.0, 0.008);
        assert_eq!(cold, ISO15099_LOW_H_CONV_LIMIT_W_M2_K);
        for humidity in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.001] {
            assert_eq!(
                iso15099_window_interior_convection_w_m2_k(
                    30.0, 20.0, 1.2, 90.0, 101_325.0, humidity
                ),
                ISO15099_LOW_H_CONV_LIMIT_W_M2_K,
                "invalid humidity {humidity} must not be reinterpreted as dry air"
            );
        }
    }

    #[test]
    fn site_pressure_lowers_the_coefficient_at_altitude() {
        let sea_level =
            iso15099_window_interior_convection_w_m2_k(5.0, 20.0, 1.2192, 90.0, 101_325.0, 0.008);
        let denver = iso15099_window_interior_convection_w_m2_k(
            5.0,
            20.0,
            1.2192,
            90.0,
            standard_pressure_pa(1650.0),
            0.008,
        );
        assert!(
            denver < sea_level,
            "altitude must lower Ra: {denver} vs {sea_level}"
        );
        assert!(denver > 0.5 * sea_level);
    }
    #[test]
    fn analytic_temperature_derivatives_match_finite_differences() {
        // One case per TiltKind and per derivative sub-regime: LowTilt (5 deg),
        // Vertical sub-/super-critical (90 deg), Steep low-clamped / interior /
        // high-clamped (120 deg), and Downward / capped (180 deg).
        let cases = [
            ("low_tilt", 1.2192, 5.0, 15.0, 25.0),
            ("vertical_subcritical", 1.2192, 90.0, 15.0, 25.0),
            ("vertical_supercritical", 4.0, 90.0, 51.0, 21.0),
            ("steep_low_clamped", 0.05, 120.0, 19.0, 20.0),
            ("steep_interior", 2.0, 120.0, 10.0, 20.0),
            ("steep_high_clamped", 5.0, 120.0, -9.0, 21.0),
            ("downward", 1.2192, 180.0, 15.0, 25.0),
            ("downward_capped", 5.0, 180.0, 0.0, 30.0),
        ];
        let pressure = 101_325.0;
        let humidity = 0.008;
        for (label, height, tilt, surface_c, air_c) in cases {
            let prepared = WindowInteriorConvectionPrepared::new(height, tilt);
            let (h, dh_surface, dh_air) =
                prepared.h_and_derivatives_w_m2_k(surface_c, air_c, pressure, humidity);
            let eps = 1.0e-5;
            let h_surface_plus = prepared.h_w_m2_k(surface_c + eps, air_c, pressure, humidity);
            let h_surface_minus = prepared.h_w_m2_k(surface_c - eps, air_c, pressure, humidity);
            let finite_surface = (h_surface_plus - h_surface_minus) / (2.0 * eps);
            let h_air_plus = prepared.h_w_m2_k(surface_c, air_c + eps, pressure, humidity);
            let h_air_minus = prepared.h_w_m2_k(surface_c, air_c - eps, pressure, humidity);
            let finite_air = (h_air_plus - h_air_minus) / (2.0 * eps);
            assert!(
                (h - prepared.h_w_m2_k(surface_c, air_c, pressure, humidity)).abs() < 1e-14,
                "{label}: value/derivative evaluation mismatch"
            );
            assert!(
                (dh_surface - finite_surface).abs() < 1e-4 * dh_surface.abs().max(1.0),
                "{label}: surface derivative at ({surface_c},{air_c}): analytic {dh_surface}, finite {finite_surface}, h {h}"
            );
            assert!(
                (dh_air - finite_air).abs() < 1e-4 * dh_air.abs().max(1.0),
                "{label}: air derivative at ({surface_c},{air_c}): analytic {dh_air}, finite {finite_air}, h {h}"
            );
        }
    }
}
