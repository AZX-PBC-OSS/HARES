//! Design-day and coupled DC-gain autosizing behaviour over opaque exterior
//! surfaces.

use std::collections::HashMap;
use std::time::Duration;

use hares_envelope::{
    BoundaryCategory, ExteriorSurfaceInfo, OutputMapping, StateSpaceModel, StateSpaceWiring,
    ThermalSolver, ThermalSolverConfig,
};
use hares_types::{DomainSolver, PortSlots, ZoneId};
use nalgebra::DMatrix;

mod common;

const ZONE: ZoneId = ZoneId(1);

fn zone_temp(update: &hares_types::DomainUpdate) -> f64 {
    update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == ZONE)
        .expect("zone must be in output")
        .1
}

/// Heating autosizing must apply the same opaque exterior longwave coupling
/// as the runtime operator. With no solar or internal gains, a cold exterior
/// surface increases the load only when its radiative conductance is active.
#[test]
fn heating_design_day_applies_opaque_exterior_longwave() {
    let solver_with_lwr = |with_lwr: bool| {
        common::design_day_solver_with_opaque_surface(with_lwr.then_some(0.0), 0.0)
    };

    let mut env = common::design_day_env(21.0, -10.0, -10.0);
    env.time_res = chrono::Duration::seconds(3600);
    let ports = PortSlots::default();
    let runtime_without_lwr = solver_with_lwr(false)
        .resolve_new(&ports, &env, Duration::from_secs(3600))
        .unwrap();
    let runtime_with_lwr = solver_with_lwr(true)
        .resolve_new(&ports, &env, Duration::from_secs(3600))
        .unwrap();
    assert!(
        zone_temp(&runtime_with_lwr) < zone_temp(&runtime_without_lwr),
        "the fixture must activate exterior LWR during ordinary stepping"
    );

    let without_lwr = solver_with_lwr(false)
        .autosize_design_day_heating(ZONE, 21.0, -10.0)
        .unwrap();
    let with_lwr = solver_with_lwr(true)
        .autosize_design_day_heating(ZONE, 21.0, -10.0)
        .unwrap();

    assert!(without_lwr.is_finite() && without_lwr > 0.0);
    assert!(
        with_lwr > without_lwr,
        "opaque exterior LWR must increase the heating design load: \
         with={with_lwr} W, without={without_lwr} W"
    );
}

/// Iterative exterior surfaces inject only their radiation fraction of
/// absorbed solar during runtime stepping. Design-day sizing must use that
/// same split rather than injecting the full irradiance into the RC node.
/// The fixture holds the wall node close to the zone target so the rad_frac
/// current-divider split is not confounded by the skin-convection response.
#[test]
fn cooling_design_day_scales_iterative_surface_solar_with_radiation_fraction() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let load = |rad_frac, absorptance| {
        common::design_day_solver_with_opaque_surface(Some(rad_frac), absorptance)
            .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };

    let full_solar_delta = load(1.0, 0.8) - load(1.0, 0.0);
    let half_solar_delta = load(0.5, 0.8) - load(0.5, 0.0);

    assert!(full_solar_delta > 0.0);
    let solar_delta_ratio = half_solar_delta / full_solar_delta;
    assert!(
        (0.45..=0.55).contains(&solar_delta_ratio),
        "solar-induced cooling load must scale with rad_frac: full={full_solar_delta} W, \
         half={half_solar_delta} W, ratio={solar_delta_ratio}"
    );
}

/// Public DC-gain heating autosizing must apply the same opaque exterior
/// longwave coupling as runtime stepping and design-day sizing.
#[test]
fn dc_gain_heating_autosize_applies_opaque_exterior_longwave() {
    let without_lwr = common::design_day_solver_with_opaque_surface(None, 0.0)
        .autosize_capacity(ZONE, 21.0, -10.0);
    let with_lwr = common::design_day_solver_with_opaque_surface(Some(0.0), 0.0)
        .autosize_capacity(ZONE, 21.0, -10.0);

    assert!(without_lwr.is_finite() && without_lwr > 0.0);
    assert!(
        with_lwr > without_lwr,
        "opaque exterior LWR must increase the DC-gain heating capacity: \
         with={with_lwr} W, without={without_lwr} W"
    );
}

/// Public DC-gain heating autosizing must converge the nonlinear iterative
/// exterior-skin balance when no solar irradiance is present.
#[test]
fn dc_gain_heating_autosize_converges_iterative_surface_without_solar() {
    let without_lwr = common::design_day_solver_with_opaque_surface(None, 0.0)
        .autosize_capacity(ZONE, 21.0, -10.0);
    assert!(without_lwr.is_finite() && without_lwr > 0.0);

    let surface = hares_envelope::ExteriorSurface {
        area_m2: 200.0,
        emissivity: 0.9,
        sky_view_factor: hares_envelope::sky_view_factor(90.0),
        beta: hares_envelope::longwave_radiation::beta_factor(90.0),
    };
    for rad_res_k_w in [0.0, 0.001] {
        let with_iterative_lwr =
            common::design_day_solver_with_opaque_surface_skin(Some(0.5), 0.0, 0.9, rad_res_k_w, 1)
                .autosize_capacity(ZONE, 21.0, -10.0);
        // Live zero-wind exterior convection is part of the exterior skin
        // balance: TARP natural convection h = 1.31 * |T_skin - T_air|^(1/3)
        // on this vertical wall (Walton 1983 NBSSIR 83-2655), with the
        // baseline film conductance zero because the synthetic model carries
        // no static exterior film.
        let t_ext = -10.0;
        let g_zone_wall = common::DESIGN_DAY_ZONE_WALL_CONDUCTANCE_W_K;
        let convection_w = |skin_c: f64| {
            let h_live = hares_physics::film_coefficients::tarp_h_natural(
                90.0,
                (skin_c - t_ext).abs(),
                skin_c >= t_ext,
            );
            h_live * surface.area_m2 * (t_ext - skin_c)
        };
        let wall_balance = |wall_c: f64| {
            let initial_skin_c = 0.5 * wall_c + 0.5 * t_ext;
            let skin_c = if rad_res_k_w == 0.0 {
                initial_skin_c
            } else {
                let skin_balance = |skin_c: f64| {
                    skin_c
                        - initial_skin_c
                        - (hares_envelope::exterior_longwave_w(&surface, t_ext, t_ext, skin_c)
                            + convection_w(skin_c))
                            * rad_res_k_w
                };
                let mut lower = -100.0;
                let mut upper = 100.0;
                for _ in 0..80 {
                    let midpoint = 0.5 * (lower + upper);
                    if skin_balance(midpoint) > 0.0 {
                        upper = midpoint;
                    } else {
                        lower = midpoint;
                    }
                }
                0.5 * (lower + upper)
            };
            let exterior_w = hares_envelope::exterior_longwave_w(&surface, t_ext, t_ext, skin_c)
                + convection_w(skin_c);
            g_zone_wall * (21.0 - wall_c) + 0.5 * exterior_w
        };
        let mut lower = -10.0;
        let mut upper = 21.0;
        for _ in 0..80 {
            let midpoint = 0.5 * (lower + upper);
            if wall_balance(midpoint) > 0.0 {
                lower = midpoint;
            } else {
                upper = midpoint;
            }
        }
        let wall_c = 0.5 * (lower + upper);
        let expected_w = g_zone_wall * (21.0 - wall_c) + 50.0 * (21.0 - t_ext);

        assert!(
            with_iterative_lwr > without_lwr,
            "iterative-surface heating autosize must exceed the no-LWR load: \
             rad_res={rad_res_k_w}, actual={with_iterative_lwr} W, \
             no-LWR={without_lwr} W, expected={expected_w} W"
        );
        assert!(
            (with_iterative_lwr - expected_w).abs() < 0.5,
            "heating autosize must match the independent nonlinear wall and skin balance: \
             rad_res={rad_res_k_w}, actual={with_iterative_lwr} W, expected={expected_w} W"
        );
    }
}

/// Public DC-gain cooling autosizing must scale iterative opaque-surface solar
/// injection by rad_frac rather than injecting full absorbed irradiance.
/// Uses near-zero emissivity and the high-conductance wall fixture to isolate
/// the solar current-divider split from nonlinear longwave reradiation and
/// skin-convection feedback on the insulated wall node.
#[test]
fn dc_gain_cooling_autosize_scales_iterative_surface_solar_with_radiation_fraction() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let cooling_load = |rad_frac, absorptance| {
        -common::design_day_solver_with_opaque_surface_emissivity(Some(rad_frac), absorptance, 1e-4)
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };

    let full_solar_delta = cooling_load(1.0, 0.8) - cooling_load(1.0, 0.0);
    let half_solar_delta = cooling_load(0.5, 0.8) - cooling_load(0.5, 0.0);

    assert!(full_solar_delta > 0.0);
    let solar_delta_ratio = half_solar_delta / full_solar_delta;
    assert!(
        (0.45..=0.55).contains(&solar_delta_ratio),
        "DC-gain solar-induced cooling load must scale with rad_frac: \
         full={full_solar_delta} W, half={half_solar_delta} W, ratio={solar_delta_ratio}"
    );
}

/// Multiple exterior faces of one wall must accumulate their nonlinear
/// injections and solar irradiance without changing the physical wall load.
#[test]
fn dc_gain_autosize_combines_surfaces_sharing_a_wall_node() {
    let single = common::design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 1);
    let split =
        common::design_day_solver_with_opaque_surface_layout(Some(0.5), 0.8, 0.9, 0.001, true);
    let single_heating_w = single.autosize_capacity(ZONE, 21.0, -10.0);
    let split_heating_w = split.autosize_capacity(ZONE, 21.0, -10.0);
    assert!(
        (split_heating_w - single_heating_w).abs() < 1e-6,
        "split-wall heating must match the equivalent single wall: \
         single={single_heating_w} W, split={split_heating_w} W"
    );

    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let single_cooling_w = single
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .unwrap();
    let split_cooling_w = split
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .unwrap();
    assert!(
        (split_cooling_w - single_cooling_w).abs() < 1e-6,
        "split-wall cooling must match the equivalent single wall: \
         single={single_cooling_w} W, split={split_cooling_w} W"
    );
}

/// Ordinary-emissivity cooling cases must also converge the nonlinear
/// exterior-skin balance across radiation fractions and skin resistances.
#[test]
fn dc_gain_cooling_autosize_converges_iterative_surface_with_longwave() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    for rad_res_k_w in [0.0, 0.001] {
        for rad_frac in [0.25, 0.5, 1.0] {
            let capacity_w = common::design_day_solver_with_opaque_surface_skin(
                Some(rad_frac),
                0.8,
                0.9,
                rad_res_k_w,
                1,
            )
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap();
            assert!(
                capacity_w.is_finite() && capacity_w < 0.0,
                "cooling autosize must converge with ordinary longwave: \
                 rad_frac={rad_frac}, rad_res={rad_res_k_w}, capacity={capacity_w} W"
            );
        }
    }
}

/// The steady-state coupled autosize must not depend on the runtime skin
/// iteration budget: a fine-timestep config's `n_iter = 1` is a transient
/// budget, while the sizing solve converges the design skin balance.
#[test]
fn dc_gain_cooling_autosize_converges_independent_of_skin_iteration_budget() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let load = |n_iter| {
        -common::design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 1e-4, 0.001, n_iter)
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };
    let one_iteration = load(1);
    let converged_iterations = load(64);

    assert!(one_iteration.is_finite() && converged_iterations.is_finite());
    assert!(
        ((one_iteration - converged_iterations).abs() / converged_iterations.abs()) < 1e-6,
        "steady-state cooling autosize must be independent of the runtime skin \
         iteration budget: n_iter=1 gave {one_iteration} W, n_iter=64 gave \
         {converged_iterations} W"
    );
}

/// Design-day and coupled DC-gain cooling autosizers must assign irradiance
/// slots with the same surface predicate they use to build the irradiance
/// vector: a mismatched window registration ahead of two opaque surfaces must
/// never silently shift later surfaces onto the wrong solar slot or zero.
#[test]
fn design_day_autosizing_aligns_iterative_solar_slots_with_mismatched_window_registration() {
    let build_solver =
        |window_cat: Option<BoundaryCategory>, window_rad_frac: f64, in_window_properties: bool| {
            let c_zone = 200_000.0_f64;
            let c_wall = 500_000.0_f64;
            let g_out = 50.0_f64;
            let g_wall_a = 80.0_f64;
            let g_wall_b = 120.0_f64;
            // States: 0 = zone air, 1 = north wall, 2 = horizontal roof.
            // Inputs: 0 = outdoor, 1 = zone sensible, 2 = surface 10 (inert window),
            //         3 = surface 20 (north wall), 4 = surface 30 (roof).
            let a_c = DMatrix::from_row_slice(
                3,
                3,
                &[
                    -(g_out + g_wall_a + g_wall_b) / c_zone,
                    g_wall_a / c_zone,
                    g_wall_b / c_zone,
                    g_wall_a / c_wall,
                    -g_wall_a / c_wall,
                    0.0,
                    g_wall_b / c_wall,
                    0.0,
                    -g_wall_b / c_wall,
                ],
            );
            let b_c = DMatrix::from_row_slice(
                3,
                5,
                &[
                    g_out / c_zone,
                    1.0 / c_zone,
                    1.0 / c_zone,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0 / c_wall,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0 / c_wall,
                ],
            );
            let mapping = OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: vec![],
            };
            let model = StateSpaceModel::from_continuous(&a_c, &b_c, 3600.0, &mapping).unwrap();
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZONE, 0)]),
                zone_output_indices: HashMap::from([(ZONE, 0)]),
                zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
                outdoor_temp_input_indices: vec![0],
                solar_input_indices: HashMap::from([(10, 2)]),
                c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
                ..Default::default()
            };
            let mut env = common::design_day_env(21.0, 35.0, 35.0);
            env.time_res = chrono::Duration::seconds(3600);
            let mut window_properties = HashMap::new();
            if in_window_properties {
                window_properties.insert(
                    10,
                    hares_envelope::WindowSolarProperties {
                        shgc: 0.0,
                        winter_shgc: 0.0,
                        u_factor_w_m2_k: 1.8,
                        area_m2: 0.0,
                        transmittance: 0.0,
                        winter_transmittance: 0.0,
                        radiation_frac: 0.5,
                        glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.45),
                        tilt_deg: 90.0,
                        azimuth_deg: 180.0,
                        overhang: None,
                    },
                );
            }
            let config = ThermalSolverConfig {
                indoor_zone_id: ZONE,
                window_properties,
                window_zone_ids: HashMap::from([(10, ZONE)]),
                exterior_surfaces: vec![
                    // Inert surface 10 placed ahead of two opaque iterative surfaces
                    // so any predicate disagreement shifts their irradiance slots.
                    ExteriorSurfaceInfo {
                        surface_id: 10,
                        state_index: 0,
                        input_index: 2,
                        area_m2: 0.0,
                        emissivity: 0.9,
                        tilt_deg: 90.0,
                        azimuth_deg: 180.0,
                        rad_frac: window_rad_frac,
                        rad_res_k_w: 0.0,
                        local_wind_factor: 1.0,
                        roughness_factor: 1.67,
                        baseline_conductance_w_k: 0.0,
                        absorptance: 0.0,
                        boundary_category: window_cat,
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                    // Opaque surface 20: north vertical wall (low July-noon POA).
                    ExteriorSurfaceInfo {
                        surface_id: 20,
                        state_index: 1,
                        input_index: 3,
                        area_m2: 80.0,
                        emissivity: 0.9,
                        tilt_deg: 90.0,
                        azimuth_deg: 0.0,
                        rad_frac: 0.5,
                        rad_res_k_w: 0.001,
                        local_wind_factor: 1.0,
                        roughness_factor: 1.67,
                        baseline_conductance_w_k: 0.0,
                        absorptance: 0.9,
                        boundary_category: Some(BoundaryCategory::Wall),
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                    // Opaque surface 30: horizontal roof (high July-noon POA).
                    ExteriorSurfaceInfo {
                        surface_id: 30,
                        state_index: 2,
                        input_index: 4,
                        area_m2: 80.0,
                        emissivity: 0.9,
                        tilt_deg: 0.0,
                        azimuth_deg: 0.0,
                        rad_frac: 0.5,
                        rad_res_k_w: 0.001,
                        local_wind_factor: 1.0,
                        roughness_factor: 1.67,
                        baseline_conductance_w_k: 0.0,
                        absorptance: 0.9,
                        boundary_category: Some(BoundaryCategory::Roof),
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                ],
                ..ThermalSolverConfig::new(ZONE)
            };
            ThermalSolver::new(model, wiring, config, 3600.0, &env, 21.0)
        };

    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };

    // Control: surface 10 is an inert Window with rad_frac = 0.0 and no
    // window_properties entry, so neither builder pushes an entry for it.
    let control =
        build_solver(Some(BoundaryCategory::Window), 0.0, false).expect("control solver builds");
    let control_dd = control
        .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .expect("control design-day cooling");
    let control_dc = control
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .expect("control DC-gain cooling");

    // Mismatch A: Window category with rad_frac > 0.0 and no window_properties
    // entry. Either config validation rejects it or run_design_day keeps
    // surfaces 20 and 30 aligned with the control.
    match build_solver(Some(BoundaryCategory::Window), 0.5, false) {
        Ok(window_rad_solver) => {
            let actual_dd = window_rad_solver
                .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("design-day cooling with Window rad_frac > 0");
            assert!(
                (actual_dd - control_dd).abs() < 1e-6,
                "inert Window with rad_frac > 0 must not shift subsequent opaque surface \
                 irradiance slots in run_design_day: actual={actual_dd} W, control={control_dd} W"
            );
        }
        Err(hares_envelope::ThermalSolverError::Configuration(_)) => {}
        Err(other) => {
            panic!("unexpected solver construction error for Window rad_frac > 0: {other}")
        }
    }

    // Mismatch B: surface 10 is in window_properties but carries a non-Window
    // boundary_category and rad_frac > 0.0. Either config validation rejects
    // the contradiction or both autosizers keep surfaces 20 and 30 aligned.
    match build_solver(Some(BoundaryCategory::Wall), 0.5, true) {
        Ok(mismatched_cat_solver) => {
            let actual_dc = mismatched_cat_solver
                .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("DC-gain cooling with window_properties/category mismatch");
            assert!(
                (actual_dc - control_dc).abs() < 1e-6,
                "mismatched window_properties entry must not shift subsequent opaque surface \
                 irradiance slots in autosize_capacity_cooling: actual={actual_dc} W, \
                 control={control_dc} W"
            );
            let actual_dd = mismatched_cat_solver
                .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("design-day cooling with window_properties/category mismatch");
            assert!(
                (actual_dd - control_dd).abs() < 1e-6,
                "mismatched window_properties entry must not shift subsequent opaque surface \
                 irradiance slots in run_design_day: actual={actual_dd} W, control={control_dd} W"
            );
        }
        Err(hares_envelope::ThermalSolverError::Configuration(_)) => {}
        Err(other) => panic!("unexpected solver construction error for window mismatch: {other}"),
    }
}

/// Coupled DC-gain cooling autosizing must propagate numerical failures as
/// typed errors rather than returning `Ok(0.0)`.
#[test]
fn autosize_capacity_cooling_propagates_coupled_solver_failures_as_errors() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let solver = common::design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 4);

    let non_finite = solver.autosize_capacity_cooling(ZONE, 21.0, f64::NAN, site, 0.0);
    assert!(
        non_finite.is_err(),
        "non-finite outdoor design temperature must fail closed, got {non_finite:?}"
    );

    let below_abs_zero = solver.autosize_capacity_cooling(ZONE, 21.0, -300.0, site, 0.0);
    assert!(
        below_abs_zero.is_err(),
        "coupled exterior skin failure below absolute zero must return Err, got {below_abs_zero:?}"
    );

    let zero_resistance =
        common::design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.0, 4);
    let zero_resistance_result =
        zero_resistance.autosize_capacity_cooling(ZONE, 21.0, -300.0, site, 0.0);
    assert!(
        zero_resistance_result.is_err(),
        "a zero-resistance skin must also reject temperatures below absolute zero, \
         got {zero_resistance_result:?}"
    );
}

#[test]
fn autosize_capacity_cooling_rejects_non_finite_targets_without_exterior_surfaces() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let solver = common::design_day_solver_with_opaque_surface(None, 0.0);

    for target_c in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let result = solver.autosize_capacity_cooling(ZONE, target_c, 35.0, site, 0.0);
        assert!(
            matches!(
                result,
                Err(hares_envelope::ThermalSolverError::AutosizeFailed { .. })
            ),
            "non-finite target {target_c} must return a typed autosizing error, got {result:?}"
        );
    }
}

/// Builds an n-zone air-node model for simultaneous design-day sizing tests.
///
/// Every zone exchanges `ua_ext_w_k` with outdoor air, each `(a, b, g)`
/// coupling adds a symmetric interior conductance [W/K], and each zone's
/// sensible column is its own HVAC input.
fn multi_zone_design_day_solver(
    n: usize,
    capacitances: &[f64],
    ua_ext_w_k: &[f64],
    interior_couplings: &[(usize, usize, f64)],
    doorways: Vec<hares_envelope::DoorwayConfig>,
    multi_zone: bool,
) -> ThermalSolver {
    let mut a_c = DMatrix::zeros(n, n);
    let mut b_c = DMatrix::zeros(n, n + 1);
    for i in 0..n {
        a_c[(i, i)] -= ua_ext_w_k[i] / capacitances[i];
        b_c[(i, 0)] = ua_ext_w_k[i] / capacitances[i];
        b_c[(i, i + 1)] = 1.0 / capacitances[i];
    }
    for &(a, b, conductance) in interior_couplings {
        a_c[(a, a)] -= conductance / capacitances[a];
        a_c[(a, b)] += conductance / capacitances[a];
        a_c[(b, b)] -= conductance / capacitances[b];
        a_c[(b, a)] += conductance / capacitances[b];
    }
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
        input_to_output: vec![],
    };
    let dt_s = 900.0;
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping)
        .expect("multi-zone design-day model must be stable");
    let zone_ids: Vec<ZoneId> = (0..n).map(|i| ZoneId(i as u16 + 1)).collect();
    let wiring = StateSpaceWiring {
        zone_state_indices: zone_ids
            .iter()
            .enumerate()
            .map(|(i, zone)| (*zone, i))
            .collect(),
        zone_output_indices: zone_ids
            .iter()
            .enumerate()
            .map(|(i, zone)| (*zone, i))
            .collect(),
        zone_sensible_input_indices: zone_ids
            .iter()
            .enumerate()
            .map(|(i, zone)| (*zone, i + 1))
            .collect(),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: zone_ids
            .iter()
            .enumerate()
            .map(|(i, zone)| (*zone, capacitances[i]))
            .collect(),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: zone_ids[0],
        multi_zone,
        doorways,
        ..ThermalSolverConfig::new(zone_ids[0])
    };
    let mut env = common::design_day_env(20.0, -10.0, -10.0);
    env.zones = zone_ids
        .iter()
        .map(|zone| hares_types::ZoneState {
            id: *zone,
            temperature_c: 20.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        })
        .collect();
    ThermalSolver::new(model, wiring, config, dt_s, &env, 20.0)
        .expect("multi-zone design-day solver constructs")
}

fn zone_capacity(results: &[(ZoneId, f64)], zone: ZoneId) -> f64 {
    results
        .iter()
        .find(|(id, _)| *id == zone)
        .map(|(_, capacity)| *capacity)
        .expect("zone must appear in the sizing results")
}

/// Multi-zone heating sizing holds both conditioned zones simultaneously at
/// their own targets while the unconditioned interior zone floats free, so
/// each zone's capacity matches its steady-state coupled balance including
/// the floating zone's equilibrium temperature.
#[test]
fn multi_zone_heating_design_day_holds_targets_and_floats_unconditioned_zone() {
    let capacitances = [100_000.0, 100_000.0, 100_000.0];
    let ua_ext = [40.0, 60.0, 20.0];
    // Zone 1 <-> Zone 2 partition, Zone 2 <-> floating Zone 3 partition.
    let couplings = [(0, 1, 20.0), (1, 2, 30.0)];
    let solver =
        multi_zone_design_day_solver(3, &capacitances, &ua_ext, &couplings, Vec::new(), true);
    let targets = [(ZoneId(1), 21.0), (ZoneId(2), 18.0)];
    let results = solver
        .autosize_design_day_heating_multizone(&targets, -10.0)
        .expect("multi-zone heating design day converges");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0, ZoneId(1));
    assert_eq!(results[1].0, ZoneId(2));

    let t_out = -10.0;
    let (t1, t2) = (21.0, 18.0);
    // Floating zone 3 has no HVAC input: balance its outdoor loss against
    // the interior coupling to Zone 2.
    let t3 = (ua_ext[2] * t_out + 30.0 * t2) / (ua_ext[2] + 30.0);
    let expected_q1 = ua_ext[0] * (t1 - t_out) + 20.0 * (t1 - t2);
    let expected_q2 = ua_ext[1] * (t2 - t_out) + 20.0 * (t2 - t1) + 30.0 * (t2 - t3);

    let q1 = zone_capacity(&results, ZoneId(1));
    let q2 = zone_capacity(&results, ZoneId(2));
    assert!(
        (q1 - expected_q1).abs() < 1e-4,
        "zone 1 capacity {q1} W must match its coupled steady-state load {expected_q1} W"
    );
    assert!(
        (q2 - expected_q2).abs() < 1e-4,
        "zone 2 capacity {q2} W must include the heat drawn by the floating \
         zone 3 ({expected_q2} W expected), not an independent-zone load"
    );
    assert!(
        (t3 - 6.8).abs() < 1e-9,
        "fixture equilibrium sanity check: floating temperature {t3} C"
    );
}

/// A strongly coupled room that its warmer neighbor already keeps above its
/// heating target has no heating design load. Its cooling demand must not be
/// converted into heating capacity by taking an absolute value.
#[test]
fn multi_zone_heating_design_day_does_not_size_from_cooling_demand() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [40.0, 10.0];
    let solver = multi_zone_design_day_solver(
        2,
        &capacitances,
        &ua_ext,
        &[(0, 1, 200.0)],
        Vec::new(),
        true,
    );
    let results = solver
        .autosize_design_day_heating_multizone(&[(ZoneId(1), 24.0), (ZoneId(2), 18.0)], -10.0)
        .expect("the coupled heating design day converges");

    let zone_2_balance_w = ua_ext[1] * (18.0 + 10.0) + 200.0 * (18.0 - 24.0);
    assert!(
        zone_2_balance_w < 0.0,
        "the fixture needs cooling in zone 2"
    );
    assert!(
        zone_capacity(&results, ZoneId(1)) > 0.0,
        "the warmer zone still needs heating"
    );
    assert_eq!(
        zone_capacity(&results, ZoneId(2)),
        0.0,
        "zone 2 has no positive heating design load"
    );
}

/// The cooling counterpart: a colder neighboring zone can cover a room's
/// entire envelope cooling load. That heating demand is not cooling capacity.
#[test]
fn multi_zone_cooling_design_day_does_not_size_from_heating_demand() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [50.0, 10.0];
    let solver = multi_zone_design_day_solver(
        2,
        &capacitances,
        &ua_ext,
        &[(0, 1, 300.0)],
        Vec::new(),
        true,
    );
    let targets = [(ZoneId(1), 20.0), (ZoneId(2), 26.0)];
    let results = solver
        .autosize_design_day_cooling_multizone(
            &targets,
            35.0,
            hares_envelope::thermal_solver::SiteLocation::default(),
            &[(ZoneId(1), 0.0), (ZoneId(2), 0.0)],
        )
        .expect("the coupled cooling design day converges");

    assert!(
        zone_capacity(&results, ZoneId(1)) > 0.0,
        "the colder zone still needs cooling"
    );
    assert_eq!(
        zone_capacity(&results, ZoneId(2)),
        0.0,
        "zone 2 needs heating from its neighbor, not a cooling nameplate"
    );
}

/// Multi-zone cooling sizing applies each zone's own sensible internal gain
/// rather than duplicating the whole-building gain in every zone.
#[test]
fn multi_zone_cooling_design_day_applies_per_zone_internal_gains() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [50.0, 50.0];
    let solver = multi_zone_design_day_solver(2, &capacitances, &ua_ext, &[], Vec::new(), true);
    let targets = [(ZoneId(1), 24.0), (ZoneId(2), 24.0)];
    let site = hares_envelope::thermal_solver::SiteLocation::default();
    let with_gains = solver
        .autosize_design_day_cooling_multizone(
            &targets,
            35.0,
            site,
            &[(ZoneId(1), 100.0), (ZoneId(2), 400.0)],
        )
        .expect("multi-zone cooling design day converges");
    let q1 = zone_capacity(&with_gains, ZoneId(1));
    let q2 = zone_capacity(&with_gains, ZoneId(2));
    assert!(q1.is_finite() && q1 > 0.0 && q2.is_finite() && q2 > 0.0);
    assert!(
        (q2 - q1 - 300.0).abs() < 1e-6,
        "identical zones must differ only by their internal gains: \
         zone1={q1} W, zone2={q2} W"
    );

    let missing =
        solver.autosize_design_day_cooling_multizone(&targets, 35.0, site, &[(ZoneId(1), 100.0)]);
    assert!(
        missing.is_err(),
        "a missing per-zone internal gain must fail closed, got {missing:?}"
    );
    let duplicate = solver.autosize_design_day_cooling_multizone(
        &targets,
        35.0,
        site,
        &[(ZoneId(1), 100.0), (ZoneId(1), 150.0), (ZoneId(2), 400.0)],
    );
    assert!(
        duplicate.is_err(),
        "duplicate per-zone internal gains must fail closed, got {duplicate:?}"
    );
}

/// A doorway's sizing open fraction, not its runtime schedule fraction,
/// governs its design-day mixing: a closed doorway isolates the floating
/// room while an open archway pulls its load into the conditioned zone.
#[test]
fn doorway_sizing_open_fraction_controls_design_day_load() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [50.0, 30.0];
    let sizing_capacity = |sizing_open_fraction: f64| {
        let doorway = hares_envelope::DoorwayConfig::new(
            "living-sunroom",
            ZoneId(1),
            ZoneId(2),
            0.9,
            2.1,
            hares_envelope::DoorwayOpenFraction::Constant(1.0),
        )
        .with_sizing_open_fraction(sizing_open_fraction);
        multi_zone_design_day_solver(2, &capacitances, &ua_ext, &[], vec![doorway], true)
            .autosize_design_day_heating_multizone(&[(ZoneId(1), 21.0)], -10.0)
            .expect("design day converges")
            .into_iter()
            .next()
            .expect("one target")
            .1
    };

    let closed = sizing_capacity(0.0);
    let open = sizing_capacity(1.0);
    let expected_closed = ua_ext[0] * (21.0 + 10.0);
    assert!(
        (closed - expected_closed).abs() < 1e-4,
        "closed doorway must isolate the floating room: actual={closed} W, \
         expected={expected_closed} W"
    );
    assert!(
        open > closed + 1.0,
        "an open archway must add the floating room's load to the \
         conditioned zone: closed={closed} W, open={open} W"
    );
}

/// A legacy single-conditioned-zone building keeps the scalar design-day
/// path even when a doorway to a non-indoor zone makes the solver's
/// doorway-inclusive predicate true.
#[test]
fn legacy_single_zone_design_day_ignores_non_indoor_doorways_bit_for_bit() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [50.0, 30.0];
    let doorway = hares_envelope::DoorwayConfig::new(
        "conditioned-attic-hatch",
        ZoneId(1),
        ZoneId(2),
        0.9,
        2.1,
        hares_envelope::DoorwayOpenFraction::Constant(1.0),
    )
    .with_sizing_open_fraction(1.0);
    let without_doorway =
        multi_zone_design_day_solver(2, &capacitances, &ua_ext, &[], Vec::new(), false);
    let with_doorway =
        multi_zone_design_day_solver(2, &capacitances, &ua_ext, &[], vec![doorway], false);
    let site = hares_envelope::thermal_solver::SiteLocation::default();

    let expected_heating = without_doorway
        .autosize_design_day_heating(ZoneId(1), 21.0, -10.0)
        .expect("the legacy heating design day converges");
    let actual_heating = with_doorway
        .autosize_design_day_heating(ZoneId(1), 21.0, -10.0)
        .expect("the doorway-bearing legacy heating design day converges");
    assert_eq!(actual_heating.to_bits(), expected_heating.to_bits());

    let expected_cooling = without_doorway
        .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, site, 100.0)
        .expect("the legacy cooling design day converges");
    let actual_cooling = with_doorway
        .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, site, 100.0)
        .expect("the doorway-bearing legacy cooling design day converges");
    assert_eq!(actual_cooling.to_bits(), expected_cooling.to_bits());
}

/// A non-finite per-zone gain is not a legitimate zero-load result.
#[test]
fn multi_zone_cooling_design_day_rejects_non_finite_internal_gains() {
    let capacitances = [100_000.0, 100_000.0];
    let ua_ext = [50.0, 50.0];
    let solver = multi_zone_design_day_solver(2, &capacitances, &ua_ext, &[], Vec::new(), true);
    let result = solver.autosize_design_day_cooling_multizone(
        &[(ZoneId(1), 24.0), (ZoneId(2), 24.0)],
        35.0,
        hares_envelope::thermal_solver::SiteLocation::default(),
        &[(ZoneId(1), f64::NAN), (ZoneId(2), 100.0)],
    );

    assert!(
        matches!(
            result,
            Err(hares_envelope::ThermalSolverError::Configuration(_))
        ),
        "a NaN gain must fail closed rather than returning zero capacity: {result:?}"
    );
}
