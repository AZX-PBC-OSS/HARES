use super::*;
use crate::EMISSIVITY_WINDOW;
use crate::longwave_radiation::{InteriorSurface, ScriptFCoefficients};
use hares_physics::constants::linearised_h_rad;

fn mixed_enclosure() -> (Vec<InteriorSurface>, ScriptFCoefficients) {
    let surfaces = vec![
        InteriorSurface {
            area_m2: 20.0,
            emissivity: 0.9,
        },
        InteriorSurface {
            area_m2: 12.0,
            emissivity: 0.9,
        },
        InteriorSurface {
            area_m2: 6.0,
            emissivity: EMISSIVITY_WINDOW,
        },
        InteriorSurface {
            area_m2: 15.0,
            emissivity: 0.9,
        },
    ];
    let coeffs = ScriptFCoefficients::compute(&surfaces);
    (surfaces, coeffs)
}

fn delta_for(
    surfaces: &[InteriorSurface],
    coeffs: &ScriptFCoefficients,
    temps: &[f64],
) -> (Vec<f64>, Vec<f64>) {
    let area_emissivity: Vec<f64> = surfaces.iter().map(|s| s.area_m2 * s.emissivity).collect();
    let linear_h_area: Vec<f64> = surfaces
        .iter()
        .map(|s| {
            crate::longwave_radiation::linearised_h_r(s.emissivity, STAR_MESH_REFERENCE_TEMP_C)
                * s.area_m2
        })
        .collect();
    let mut delta = vec![0.0; temps.len()];
    coeffs.exact_correction_w_into_slice(&area_emissivity, &linear_h_area, temps, &mut delta);
    let mut linear = vec![0.0; temps.len()];
    crate::longwave_radiation::interior_longwave_linearised_w_into_slice(
        surfaces,
        temps,
        STAR_MESH_REFERENCE_TEMP_C,
        &mut linear,
    );
    (delta, linear)
}

#[test]
fn exact_correction_is_zero_at_the_293k_reference_temperature() {
    let (surfaces, coeffs) = mixed_enclosure();
    let temps = [20.0; 4];
    let (delta, linear) = delta_for(&surfaces, &coeffs, &temps);
    let mut exact = [0.0; 4];
    coeffs.net_flux_w_into_slice(&temps, &mut exact);
    for i in 0..4 {
        assert!(
            exact[i].abs() < 1e-9,
            "exact flux {i} at 20 C must vanish, got {}",
            exact[i]
        );
        assert!(
            linear[i].abs() < 1e-9,
            "linearised flux {i} at 20 C must vanish, got {}",
            linear[i]
        );
        assert!(
            delta[i].abs() < 1e-9,
            "exact-minus-linear correction {i} at 20 C must vanish, got {}",
            delta[i]
        );
    }
}

#[test]
fn isothermal_enclosure_exchanges_no_net_flux_at_any_temperature() {
    let (surfaces, coeffs) = mixed_enclosure();
    for temp_c in [5.0, 20.0, 35.0, 55.0] {
        let temps = [temp_c; 4];
        let (delta, linear) = delta_for(&surfaces, &coeffs, &temps);
        let mut exact = [0.0; 4];
        coeffs.net_flux_w_into_slice(&temps, &mut exact);
        for i in 0..4 {
            assert!(
                exact[i].abs() < 1e-8,
                "isothermal exact flux {i} at {temp_c} C must vanish, got {}",
                exact[i]
            );
            assert!(
                linear[i].abs() < 1e-8,
                "isothermal linear flux {i} at {temp_c} C must vanish, got {}",
                linear[i]
            );
            assert!(
                delta[i].abs() < 1e-8,
                "isothermal correction {i} at {temp_c} C must vanish, got {}",
                delta[i]
            );
        }
    }
}

#[test]
fn enclosure_flux_correction_conserves_energy_and_redistributes_by_t4() {
    let (surfaces, coeffs) = mixed_enclosure();
    let temps = [35.0, 20.0, 10.0, 25.0];
    let (delta, linear) = delta_for(&surfaces, &coeffs, &temps);
    let mut exact = [0.0; 4];
    coeffs.net_flux_w_into_slice(&temps, &mut exact);
    let exact_sum: f64 = exact.iter().sum();
    let linear_sum: f64 = linear.iter().sum();
    let delta_sum: f64 = delta.iter().sum();
    assert!(exact_sum.abs() < 1e-8, "exact sum {exact_sum}");
    assert!(linear_sum.abs() < 1e-8, "linear sum {linear_sum}");
    assert!(delta_sum.abs() < 1e-8, "delta sum {delta_sum}");
    assert!(
        delta[0] < 0.0,
        "hot surface correction must be a net extra loss, got {}",
        delta[0]
    );
    assert!(
        delta[2] > 0.0,
        "cold surface correction must be a net extra gain, got {}",
        delta[2]
    );
}

#[test]
fn flux_correction_grows_monotonically_with_hot_surface_temperature() {
    let (surfaces, coeffs) = mixed_enclosure();
    let mut previous = 0.0_f64;
    for spread in [2.0, 5.0, 10.0, 20.0] {
        let temps = [20.0 + spread, 20.0, 20.0, 20.0];
        let (delta, _) = delta_for(&surfaces, &coeffs, &temps);
        let magnitude = delta[0].abs();
        assert!(
            magnitude > previous,
            "hot-surface correction must grow with spread: spread={spread}, \
             magnitude={magnitude}, previous={previous}"
        );
        previous = magnitude;
    }
}

#[test]
fn exact_flux_matches_t4_hand_calculation_to_machine_precision() {
    let (surfaces, coeffs) = mixed_enclosure();
    let temps = [30.0, 20.0, 10.0, 20.0];
    let mut exact = [0.0; 4];
    coeffs.net_flux_w_into_slice(&temps, &mut exact);
    let total_ea: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();
    let star4: f64 = surfaces
        .iter()
        .zip(temps.iter())
        .map(|(s, &t)| {
            let tk = t + hares_physics::constants::CELSIUS_TO_KELVIN;
            s.area_m2 * s.emissivity * tk * tk * tk * tk
        })
        .sum::<f64>()
        / total_ea;
    for (i, (surface, &temp_c)) in surfaces.iter().zip(temps.iter()).enumerate() {
        let tk = temp_c + hares_physics::constants::CELSIUS_TO_KELVIN;
        let expected = hares_physics::constants::STEFAN_BOLTZMANN
            * surface.area_m2
            * surface.emissivity
            * (star4 - tk * tk * tk * tk);
        assert!(
            (exact[i] - expected).abs() < 1e-9,
            "surface {i}: exact {} vs hand {expected}",
            exact[i]
        );
    }
}

fn assert_row_factor_jacobian_matches_finite_differences(surfaces: &[InteriorSurface]) {
    let coeffs = ScriptFCoefficients::compute(surfaces);
    let n = surfaces.len();
    let area_emissivity: Vec<f64> = surfaces.iter().map(|s| s.area_m2 * s.emissivity).collect();
    let linear_h_area: Vec<f64> = surfaces
        .iter()
        .map(|s| {
            crate::longwave_radiation::linearised_h_r(s.emissivity, STAR_MESH_REFERENCE_TEMP_C)
                * s.area_m2
        })
        .collect();
    let temps: Vec<f64> = (0..n).map(|i| 32.0 - 2.5 * i as f64).collect();
    let mut delta = vec![0.0; n];
    let mut diag = vec![0.0; n];
    let mut d_total = vec![0.0; n];
    coeffs.exact_correction_and_row_factors_w_into_slice(
        &area_emissivity,
        &linear_h_area,
        &temps,
        &mut delta,
        &mut diag,
        &mut d_total,
    );
    let inv_total_ea = 1.0 / coeffs.total_ea();
    let weights = coeffs.radiosity_weights();
    let eps = 1.0e-6;
    for j in 0..n {
        let mut plus = temps.clone();
        let mut minus = temps.clone();
        plus[j] += eps;
        minus[j] -= eps;
        let mut delta_plus = vec![0.0; n];
        let mut delta_minus = vec![0.0; n];
        coeffs.exact_correction_w_into_slice(
            &area_emissivity,
            &linear_h_area,
            &plus,
            &mut delta_plus,
        );
        coeffs.exact_correction_w_into_slice(
            &area_emissivity,
            &linear_h_area,
            &minus,
            &mut delta_minus,
        );
        let ea_weight = area_emissivity[j] * inv_total_ea;
        for i in 0..n {
            let finite_difference = (delta_plus[i] - delta_minus[i]) / (2.0 * eps);
            let mut analytic = weights[i] * d_total[j] - linear_h_area[i] * ea_weight;
            if i == j {
                analytic += diag[i];
            }
            assert!(
                (finite_difference - analytic).abs() < 1e-4,
                "n={n} jac[{i},{j}]: analytic {analytic}, finite difference {finite_difference}"
            );
        }
    }
}

#[test]
fn exact_correction_jacobian_matches_finite_differences() {
    let (surfaces, _) = mixed_enclosure();
    assert_row_factor_jacobian_matches_finite_differences(&surfaces);
    let six_surface_enclosure: Vec<InteriorSurface> = (0..6)
        .map(|i| InteriorSurface {
            area_m2: 8.0 + 3.0 * i as f64,
            emissivity: if i == 2 { EMISSIVITY_WINDOW } else { 0.9 },
        })
        .collect();
    assert_row_factor_jacobian_matches_finite_differences(&six_surface_enclosure);
}

#[test]
fn window_static_film_and_radiative_film_close_the_simple_window_interior_film() {
    let h_si = 7.344_f64;
    let h_static = crate::star_mesh_window_interior_convection_w_m2_k(h_si);
    let h_rad = linearised_h_rad(EMISSIVITY_WINDOW, 293.15);
    assert!(
        (h_static + h_rad - h_si).abs() < 1e-12,
        "static convection {h_static} + radiation {h_rad} must equal h_si {h_si}"
    );
    assert!(h_static > 0.0 && h_static < h_si);
    assert_eq!(
        crate::star_mesh_window_interior_convection_w_m2_k(h_rad - 1.0),
        hares_physics::window_convection::ISO15099_LOW_H_CONV_LIMIT_W_M2_K
    );
}
