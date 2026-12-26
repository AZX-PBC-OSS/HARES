//! Behavioural and analytical verification for the compact 2D Kiva ground
//! domain: harmonic, steady-state ISO 13370 cross-checks, discrete energy
//! closure, insulation monotonicity, mesh/timestep convergence, and heat
//! capacity override response.

mod kiva_2d_support;

use std::f64::consts::{FRAC_PI_4, PI, TAU};

use hares_physics::ground::{
    FoundationWallGroundSpec, ISO13370_R_SI_M2_K_W, ISO13370_R_SI_WALL_M2_K_W, SlabEdgeInsulation,
    SlabGroundInput, iso13370_foundation_wall_steady_state, iso13370_slab_ground,
};
use hares_physics::kiva_2d::{
    FoundationFace, FoundationFaceBoundary, GradeForcing, GroundDomain2D, GroundDomain2DConfig,
    MeshConfig,
};
use kiva_2d_support::*;

const SECONDS_PER_YEAR: f64 = 365.0 * 86_400.0;

fn harmonic_response(
    config: &GroundDomain2DConfig,
    dt_s: f64,
    years: usize,
    sample_depth_m: f64,
) -> (f64, f64) {
    let mut domain = GroundDomain2D::new(config).expect("valid harmonic domain");
    domain
        .set_face_flux_w(FoundationFace::Floor, 0.0)
        .expect("floor flux boundary");
    let forcing = zero_solar_forcing(10.0, 0.0);
    let zc = z_centers(domain.z_cell_depths_m());
    let omega = TAU / SECONDS_PER_YEAR;
    let q0_density = 50.0;
    let area = config.area_m2;
    let steps_per_year = (SECONDS_PER_YEAR / dt_s).round() as usize;
    let total_steps = steps_per_year * years;
    let mut samples = Vec::with_capacity(steps_per_year);
    let mut times = Vec::with_capacity(steps_per_year);
    for step in 0..total_steps {
        let t = (step as f64 + 1.0) * dt_s;
        let q = q0_density * area * libm::sin(omega * t);
        domain
            .set_face_flux_w(FoundationFace::Floor, q)
            .expect("valid flux");
        domain.advance(dt_s, &forcing).expect("valid step");
        if step >= total_steps.saturating_sub(steps_per_year) {
            samples.push(interpolated_temperature_at_depth(
                &domain,
                &zc,
                sample_depth_m,
            ));
            times.push(t);
        }
    }
    harmonic_amplitude_phase(&samples, &times, omega)
}

fn interpolated_temperature_at_depth(
    domain: &GroundDomain2D,
    z_centers_m: &[f64],
    depth_m: f64,
) -> f64 {
    let (upper_index, upper_depth) = z_centers_m
        .iter()
        .enumerate()
        .take_while(|&(_, &z)| z <= depth_m)
        .last()
        .map(|(index, &depth)| (index, depth))
        .unwrap_or((0, z_centers_m[0]));
    let lower_index = (upper_index + 1).min(z_centers_m.len() - 1);
    let lower_depth = z_centers_m[lower_index];
    let upper_temp = domain
        .cell_temperature_c(0, upper_index)
        .expect("upper sample cell is active");
    if upper_index == lower_index || (lower_depth - upper_depth).abs() < 1.0e-12 {
        return upper_temp;
    }
    let lower_temp = domain
        .cell_temperature_c(0, lower_index)
        .expect("lower sample cell is active");
    let fraction = (depth_m - upper_depth) / (lower_depth - upper_depth);
    upper_temp + fraction * (lower_temp - upper_temp)
}

fn zc_index(zc: &[f64], depth: f64) -> usize {
    zc.iter()
        .enumerate()
        .min_by(|a, b| {
            (a.1 - depth)
                .abs()
                .partial_cmp(&(b.1 - depth).abs())
                .expect("finite cell centre")
        })
        .map(|(index, _)| index)
        .expect("non-empty vertical mesh")
}

fn harmonic_amplitude_phase(samples: &[f64], times: &[f64], omega: f64) -> (f64, f64) {
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    let mut sin_sum = 0.0;
    let mut cos_sum = 0.0;
    for (&value, &time) in samples.iter().zip(times) {
        let centred = value - mean;
        sin_sum += centred * libm::sin(omega * time);
        cos_sum += centred * libm::cos(omega * time);
    }
    let scale = 2.0 / samples.len() as f64;
    let sin_coeff = sin_sum * scale;
    let cos_coeff = cos_sum * scale;
    let amplitude = libm::hypot(sin_coeff, cos_coeff);
    let phase = libm::atan2(cos_coeff, sin_coeff);
    (amplitude, phase)
}

fn wrap_phase(angle: f64) -> f64 {
    let mut wrapped = angle;
    while wrapped > PI {
        wrapped -= TAU;
    }
    while wrapped < -PI {
        wrapped += TAU;
    }
    wrapped
}

#[test]
fn one_dimensional_zero_solar_harmonic_matches_amplitude_and_phase() {
    // A wide slab (L_p = 20 m) with a sinusoidal foundation-face heat flux has
    // a horizontally uniform response at the centre, far from the perimeter.
    // The semi-infinite analytic response to q'' = q0 sin(omega t) is
    // T(z,t) = T_mean + q0/(k mu sqrt(2)) exp(-mu z) sin(omega t - mu z - pi/4),
    // where mu = sqrt(omega / (2 alpha)).
    let config = slab_config(1200.0, 60.0);
    let mut domain = GroundDomain2D::new(&config).expect("valid 1D harmonic domain");
    domain
        .set_face_flux_w(FoundationFace::Floor, 0.0)
        .expect("floor flux boundary");
    let forcing = zero_solar_forcing(10.0, 0.0);
    let zc = z_centers(domain.z_cell_depths_m());
    let sample_iz = zc_index(&zc, 1.5);
    let sample_depth = zc[sample_iz];

    let omega = TAU / SECONDS_PER_YEAR;
    let q0_density = 50.0;
    let area = config.area_m2;
    let dt_s = 86_400.0;
    let years = 20usize;
    let total_steps = 365 * years;
    let mut samples = Vec::with_capacity(365);
    let mut times = Vec::with_capacity(365);
    for step in 0..total_steps {
        let t = (step as f64 + 1.0) * dt_s;
        domain
            .set_face_flux_w(
                FoundationFace::Floor,
                q0_density * area * libm::sin(omega * t),
            )
            .expect("valid flux");
        domain.advance(dt_s, &forcing).expect("valid step");
        if step >= total_steps - 365 {
            samples.push(
                domain
                    .cell_temperature_c(0, sample_iz)
                    .expect("sample cell active"),
            );
            times.push(t);
        }
    }
    let (amplitude, phase) = harmonic_amplitude_phase(&samples, &times, omega);
    let alpha = SOIL_DIFFUSIVITY_M2_DAY / 86_400.0;
    let mu = libm::sqrt(omega / (2.0 * alpha));
    let expected_amplitude =
        q0_density / (SOIL_K_W_M_K * mu * libm::sqrt(2.0)) * libm::exp(-mu * sample_depth);
    let expected_phase = -mu * sample_depth - FRAC_PI_4;
    let amplitude_relative_error = (amplitude - expected_amplitude).abs() / expected_amplitude;
    let phase_error = wrap_phase(phase - expected_phase).abs();
    assert!(
        amplitude_relative_error <= 0.02,
        "harmonic amplitude error {amplitude_relative_error} exceeds 2% (amplitude={amplitude}, expected={expected_amplitude}, depth={sample_depth})"
    );
    assert!(
        phase_error <= 0.02,
        "harmonic phase error {phase_error} rad exceeds 0.02 rad (phase={phase}, expected={expected_phase})"
    );
}

#[test]
fn slab_steady_conductance_cross_checks_iso_13370_u_bf() {
    let forcing = zero_solar_forcing(0.0, 4.0);
    for (area_m2, exposed_perimeter_m) in [(140.0, 50.0), (300.0, 40.0)] {
        let config = slab_config(area_m2, exposed_perimeter_m);
        let mut domain = slab_with_boundaries(&config, 20.0, ISO13370_R_SI_M2_K_W);
        domain.solve_steady_state(&forcing).expect("steady slab");
        let heat_flow_w = domain
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor heat flow");
        let u_kernel_w_m2_k = heat_flow_w / (area_m2 * 20.0);
        // The compact geometry carries no explicit wall thickness, so the ISO
        // clause 9.3.2 oracle is evaluated at a 1 mm positive thickness limit.
        let oracle = iso13370_slab_ground(&SlabGroundInput {
            area_m2,
            exposed_perimeter_m,
            burial_depth_m: 0.0,
            soil_conductivity_w_m_k: SOIL_K_W_M_K,
            soil_diffusivity_m2_per_day: SOIL_DIFFUSIVITY_M2_DAY,
            wall_thickness_m: 0.001,
            slab_thickness_m: 0.0,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            whole_slab_insulation_r_m2_k_w: 0.0,
            vertical_edge_insulation: None,
            horizontal_edge_insulation: None,
        })
        .expect("ISO slab oracle input");
        let relative_error = (u_kernel_w_m2_k - oracle.u_eff_w_m2_k).abs() / oracle.u_eff_w_m2_k;
        assert!(
            relative_error <= 0.10,
            "slab U kernel {u_kernel_w_m2_k} differs from ISO U_bf {} by {:.1}%",
            oracle.u_eff_w_m2_k,
            relative_error * 100.0
        );
    }
}

#[test]
fn below_grade_wall_steady_conductance_cross_checks_iso_13370_u_bw() {
    let below_grade_depth_m = 1.5;
    let wall_perimeter_m = 30.0 / below_grade_depth_m;
    let wall_r_m2_k_w = 1.0;
    let config = basement_config(140.0, wall_perimeter_m, below_grade_depth_m);
    let mut domain = basement_with_boundaries(
        &config,
        20.0,
        ISO13370_R_SI_M2_K_W,
        ISO13370_R_SI_WALL_M2_K_W + wall_r_m2_k_w,
    );
    let forcing = zero_solar_forcing(0.0, 4.0);
    domain
        .solve_steady_state(&forcing)
        .expect("steady basement wall");
    let wall_heat_flow_w = domain
        .face_heat_flow_w(FoundationFace::Wall)
        .expect("wall heat flow");
    let wall_area_m2 = 30.0;
    let u_kernel_w_m2_k = wall_heat_flow_w / (wall_area_m2 * 20.0);
    let oracle = iso13370_foundation_wall_steady_state(
        &FoundationWallGroundSpec {
            area_m2: wall_area_m2,
            r_wall_m2_k_w: wall_r_m2_k_w,
            connected_slab_d_t_m: None,
        },
        below_grade_depth_m,
        SOIL_K_W_M_K,
    )
    .expect("ISO wall oracle input");
    let relative_error = (u_kernel_w_m2_k - oracle.u_bw_w_m2_k).abs() / oracle.u_bw_w_m2_k;
    assert!(
        relative_error <= 0.05,
        "wall U kernel {u_kernel_w_m2_k} differs from ISO U_bw {} by {:.1}%",
        oracle.u_bw_w_m2_k,
        relative_error * 100.0
    );
}

#[test]
fn discrete_energy_balance_closes_across_foundation_flux_and_grade_exchange() {
    let forcing = grade_forcing(5.0, 300.0, 3.0);
    let slab_config = slab_config(140.0, 50.0);
    let mut slab = GroundDomain2D::new(&slab_config).expect("valid slab domain");
    slab.set_face_flux_w(FoundationFace::Floor, 500.0)
        .expect("floor flux boundary");
    let mut total_stored_change_j = 0.0;
    let mut total_boundary_energy_j = 0.0;
    for step in 0..8 {
        let dt_s = 3_600.0 + 300.0 * step as f64;
        let forcing_step = GradeForcing {
            outdoor_air_temp_c: 5.0 + step as f64,
            sky_temp_c: 2.0 - 0.5 * step as f64,
            global_horizontal_solar_w_m2: 150.0 + 25.0 * step as f64,
            local_wind_speed_m_s: 2.0 + 0.25 * step as f64,
        };
        let before = slab.stored_energy_j();
        let outcome = slab.advance(dt_s, &forcing_step).expect("valid ADI step");
        let after = slab.stored_energy_j();
        total_stored_change_j += after - before;
        total_boundary_energy_j += outcome.net_boundary_energy_j;
        let scale = (after - before)
            .abs()
            .max(outcome.net_boundary_energy_j.abs())
            .max(1.0);
        assert!(
            ((after - before) - outcome.net_boundary_energy_j).abs() <= 1.0e-6 + 1.0e-9 * scale,
            "step {step} storage change {} != boundary energy {}",
            after - before,
            outcome.net_boundary_energy_j
        );
    }
    let scale = total_stored_change_j
        .abs()
        .max(total_boundary_energy_j.abs())
        .max(1.0);
    assert!(
        (total_stored_change_j - total_boundary_energy_j).abs() <= 1.0e-6 + 1.0e-9 * scale,
        "multi-step storage change {total_stored_change_j} != boundary energy {total_boundary_energy_j}"
    );
    assert!(
        total_boundary_energy_j > 0.0,
        "positive foundation flux plus solar gain should add energy"
    );

    // A basement wall flux path and floor Robin boundary exercise the x-sweep
    // boundary-energy accumulation as well.
    let basement_config = basement_config(140.0, 50.0, 2.4);
    let mut basement = basement_with_boundaries(&basement_config, 20.0, ISO13370_R_SI_M2_K_W, 0.0);
    basement
        .set_face_flux_w(FoundationFace::Wall, 120.0)
        .expect("wall flux boundary");
    let before = basement.stored_energy_j();
    let outcome = basement
        .advance(1_800.0, &forcing)
        .expect("valid basement step");
    let after = basement.stored_energy_j();
    let scale = (after - before)
        .abs()
        .max(outcome.net_boundary_energy_j.abs())
        .max(1.0);
    assert!(
        ((after - before) - outcome.net_boundary_energy_j).abs() <= 1.0e-6 + 1.0e-9 * scale,
        "basement storage change {} != boundary energy {}",
        after - before,
        outcome.net_boundary_energy_j
    );

    // A basement wall Robin boundary exercises the x-sweep boundary rate at
    // the intermediate ADI state T*.
    let mut robin_basement =
        basement_with_boundaries(&basement_config, 20.0, ISO13370_R_SI_M2_K_W, 1.0);
    let before = robin_basement.stored_energy_j();
    let outcome = robin_basement
        .advance(1_800.0, &forcing)
        .expect("valid robin basement step");
    let after = robin_basement.stored_energy_j();
    let scale = (after - before)
        .abs()
        .max(outcome.net_boundary_energy_j.abs())
        .max(1.0);
    assert!(
        ((after - before) - outcome.net_boundary_energy_j).abs() <= 1.0e-6 + 1.0e-9 * scale,
        "robin basement storage change {} != boundary energy {}",
        after - before,
        outcome.net_boundary_energy_j
    );
}

#[test]
fn exterior_grade_solar_convection_and_sky_longwave_forcing_drive_surface_exchange() {
    let config = slab_config(140.0, 50.0);
    let run = |forcing: GradeForcing| -> f64 {
        let mut domain = GroundDomain2D::new(&config).expect("valid domain");
        domain
            .set_face_flux_w(FoundationFace::Floor, 0.0)
            .expect("floor flux boundary");
        let before = domain.stored_energy_j();
        let outcome = domain.advance(3_600.0, &forcing).expect("valid step");
        let after = domain.stored_energy_j();
        let change = after - before;
        assert!(
            (change - outcome.net_boundary_energy_j).abs()
                <= 1.0e-6
                    + 1.0e-9
                        * change
                            .abs()
                            .max(outcome.net_boundary_energy_j.abs())
                            .max(1.0),
            "energy closure for {forcing:?}: storage={change}, boundary={}, residual={}",
            outcome.net_boundary_energy_j,
            change - outcome.net_boundary_energy_j
        );
        change
    };
    let neutral = run(GradeForcing {
        outdoor_air_temp_c: 10.0,
        sky_temp_c: 10.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 0.0,
    });
    let solar = run(GradeForcing {
        outdoor_air_temp_c: 10.0,
        sky_temp_c: 10.0,
        global_horizontal_solar_w_m2: 400.0,
        local_wind_speed_m_s: 0.0,
    });
    let colder_sky = run(GradeForcing {
        outdoor_air_temp_c: 10.0,
        sky_temp_c: -30.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 0.0,
    });
    let calm = run(GradeForcing {
        outdoor_air_temp_c: 0.0,
        sky_temp_c: 0.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 0.1,
    });
    let windy = run(GradeForcing {
        outdoor_air_temp_c: 0.0,
        sky_temp_c: 0.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 6.0,
    });
    assert!(
        solar > neutral + 1.0,
        "absorbed solar gain must add energy: solar={solar}, neutral={neutral}"
    );
    assert!(
        colder_sky < neutral - 1.0,
        "a colder sky must increase longwave loss: colder_sky={colder_sky}, neutral={neutral}"
    );
    assert!(
        windy < calm,
        "stronger grade wind must increase convective loss: windy={windy}, calm={calm}"
    );
}

#[test]
fn insulation_configurations_reduce_steady_heat_loss_monotonically() {
    let forcing = zero_solar_forcing(0.0, 4.0);
    let base_config = slab_config(140.0, 50.0);
    let baseline = {
        let mut domain = slab_with_boundaries(&base_config, 20.0, ISO13370_R_SI_M2_K_W);
        domain
            .solve_steady_state(&forcing)
            .expect("steady baseline");
        domain
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor heat flow")
    };
    let mut whole_slab = base_config;
    whole_slab.insulation.whole_slab_r_m2_k_w = 1.0;
    let mut vertical_edge = base_config;
    vertical_edge.insulation.vertical_edge_insulation =
        Some(hares_physics::ground::SlabEdgeInsulation {
            extent_m: 1.2,
            r_m2_k_w: 1.5,
        });
    let mut horizontal_edge = base_config;
    horizontal_edge.insulation.horizontal_edge_insulation =
        Some(hares_physics::ground::SlabEdgeInsulation {
            extent_m: 1.2,
            r_m2_k_w: 1.5,
        });
    let mut under_slab_horizontal = base_config;
    under_slab_horizontal
        .insulation
        .under_slab_horizontal_insulation = Some(hares_physics::ground::SlabEdgeInsulation {
        extent_m: 1.2,
        r_m2_k_w: 1.5,
    });
    for (label, config) in [
        ("whole slab", whole_slab),
        ("vertical edge", vertical_edge),
        ("horizontal edge", horizontal_edge),
        ("under-slab horizontal edge", under_slab_horizontal),
    ] {
        let mut domain = slab_with_boundaries(&config, 20.0, ISO13370_R_SI_M2_K_W);
        domain
            .solve_steady_state(&forcing)
            .expect("steady insulated slab");
        let heat_flow_w = domain
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor heat flow");
        assert!(
            heat_flow_w < baseline,
            "{label} insulation must reduce steady heat loss: {heat_flow_w} W vs baseline {baseline} W"
        );
    }

    let base_basement = basement_config(140.0, 50.0, 2.4);
    let base_heat = {
        let mut domain = basement_with_boundaries(
            &base_basement,
            20.0,
            ISO13370_R_SI_M2_K_W,
            ISO13370_R_SI_WALL_M2_K_W + 0.5,
        );
        domain
            .solve_steady_state(&forcing)
            .expect("steady basement");
        domain
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor")
            + domain.face_heat_flow_w(FoundationFace::Wall).expect("wall")
    };
    let mut insulated_basement = base_basement;
    insulated_basement.insulation.basement_wall_r_m2_k_w = 1.0;
    let mut domain = basement_with_boundaries(
        &insulated_basement,
        20.0,
        ISO13370_R_SI_M2_K_W,
        ISO13370_R_SI_WALL_M2_K_W + 0.5,
    );
    domain
        .solve_steady_state(&forcing)
        .expect("steady insulated basement");
    let insulated_heat = domain
        .face_heat_flow_w(FoundationFace::Floor)
        .expect("floor")
        + domain.face_heat_flow_w(FoundationFace::Wall).expect("wall");
    assert!(
        insulated_heat < base_heat,
        "basement wall insulation must reduce steady heat loss: {insulated_heat} W vs {base_heat} W"
    );

    let mut vertical_edge_basement = base_basement;
    vertical_edge_basement.insulation.vertical_edge_insulation =
        Some(hares_physics::ground::SlabEdgeInsulation {
            extent_m: 1.2,
            r_m2_k_w: 1.5,
        });
    let mut domain = basement_with_boundaries(
        &vertical_edge_basement,
        20.0,
        ISO13370_R_SI_M2_K_W,
        ISO13370_R_SI_WALL_M2_K_W + 0.5,
    );
    domain
        .solve_steady_state(&forcing)
        .expect("steady basement with vertical edge insulation");
    let vertical_edge_heat = domain
        .face_heat_flow_w(FoundationFace::Floor)
        .expect("floor")
        + domain.face_heat_flow_w(FoundationFace::Wall).expect("wall");
    assert!(
        vertical_edge_heat < base_heat,
        "basement slab-edge insulation must reduce steady heat loss: {vertical_edge_heat} W vs {base_heat} W"
    );
}

#[test]
fn exterior_horizontal_insulation_changes_grade_exchange_not_floor_resistance() {
    let base_config = slab_config(140.0, 50.0);
    let edge = hares_physics::ground::SlabEdgeInsulation {
        extent_m: 1.2,
        r_m2_k_w: 1.5,
    };
    let mut exterior_config = base_config;
    exterior_config.insulation.horizontal_edge_insulation = Some(edge);
    let mut under_slab_config = base_config;
    under_slab_config
        .insulation
        .under_slab_horizontal_insulation = Some(edge);

    let stored_change_with_zero_floor_flux = |config: &GroundDomain2DConfig| {
        let mut domain = GroundDomain2D::new(config).expect("valid domain");
        domain
            .set_face_flux_w(FoundationFace::Floor, 0.0)
            .expect("zero floor flux");
        let before = domain.stored_energy_j();
        domain
            .advance(3_600.0, &zero_solar_forcing(0.0, 4.0))
            .expect("valid step");
        domain.stored_energy_j() - before
    };

    let baseline = stored_change_with_zero_floor_flux(&base_config);
    let exterior = stored_change_with_zero_floor_flux(&exterior_config);
    let under_slab = stored_change_with_zero_floor_flux(&under_slab_config);
    assert!(
        exterior > baseline + 1.0,
        "exterior horizontal insulation must reduce grade heat loss: exterior={exterior}, baseline={baseline}"
    );
    assert_close(
        under_slab,
        baseline,
        1.0e-6,
        "under-slab resistance with zero floor flux",
    );
}

#[test]
fn spatial_mesh_refinement_converges_harmonic_response_below_two_percent() {
    let base_config = slab_config(1200.0, 60.0);
    let mut refined_config = base_config;
    refined_config.mesh = MeshConfig {
        minimum_cell_size_m: 0.15,
        x_growth_ratio: 1.6,
        z_growth_ratio: 1.3,
    };
    let dt_s = 86_400.0;
    let years = 12;
    let (base_amp, base_phase) = harmonic_response(&base_config, dt_s, years, 1.5);
    let (fine_amp, fine_phase) = harmonic_response(&refined_config, dt_s, years, 1.5);
    let amplitude_change = (fine_amp - base_amp).abs() / base_amp;
    let phase_change = wrap_phase(fine_phase - base_phase).abs();
    assert!(
        amplitude_change <= 0.02,
        "mesh refinement changed harmonic amplitude by {:.2}% (base={base_amp}, refined={fine_amp})",
        amplitude_change * 100.0
    );
    assert!(
        phase_change <= 0.02,
        "mesh refinement changed harmonic phase by {phase_change} rad"
    );
}

#[test]
fn timestep_refinement_converges_harmonic_response_below_two_percent() {
    let config = slab_config(1200.0, 60.0);
    let years = 12;
    let (coarse_amp, coarse_phase) = harmonic_response(&config, 86_400.0, years, 1.5);
    let (fine_amp, fine_phase) = harmonic_response(&config, 43_200.0, years, 1.5);
    let amplitude_change = (fine_amp - coarse_amp).abs() / coarse_amp;
    let phase_change = wrap_phase(fine_phase - coarse_phase).abs();
    assert!(
        amplitude_change <= 0.02,
        "dt refinement changed harmonic amplitude by {:.2}% (coarse={coarse_amp}, fine={fine_amp})",
        amplitude_change * 100.0
    );
    assert!(
        phase_change <= 0.02,
        "dt refinement changed harmonic phase by {phase_change} rad"
    );
}

#[test]
fn soil_volumetric_heat_capacity_override_changes_transient_response() {
    let base_config = slab_config(140.0, 50.0);
    let mut domain_default = GroundDomain2D::new(&base_config).expect("default domain");
    let default_capacity = domain_default.volumetric_heat_capacity_j_m3_k();
    let expected_physical_capacity = SOIL_K_W_M_K * 86_400.0 / SOIL_DIFFUSIVITY_M2_DAY;
    assert_close(
        default_capacity,
        expected_physical_capacity,
        1.0e-9,
        "default volumetric heat capacity",
    );

    let mut override_config = base_config;
    override_config.soil_volumetric_heat_capacity_j_m3_k = Some(2.0 * expected_physical_capacity);
    let mut domain_override = GroundDomain2D::new(&override_config).expect("override domain");
    assert_close(
        domain_override.volumetric_heat_capacity_j_m3_k(),
        2.0 * expected_physical_capacity,
        1.0e-9,
        "override volumetric heat capacity",
    );

    let forcing = grade_forcing(5.0, 200.0, 3.0);
    for domain in [&mut domain_default, &mut domain_override] {
        domain
            .set_face_flux_w(FoundationFace::Floor, 500.0)
            .expect("floor flux");
        domain.advance(3_600.0, &forcing).expect("transient step");
    }
    let default_top = domain_default
        .cell_temperature_c(0, 0)
        .expect("top cell active")
        - 10.0;
    let override_top = domain_override
        .cell_temperature_c(0, 0)
        .expect("top cell active")
        - 10.0;
    assert!(
        default_top.abs() > override_top.abs(),
        "doubling the soil heat capacity must slow the transient: default={default_top}, override={override_top}"
    );
    assert!(
        override_top.abs() > 0.1 * default_top.abs(),
        "the override domain should still warm, got {override_top}"
    );
}

#[test]
fn energyplus_parity_capacity_constant_is_the_pinned_product_and_drives_the_domain() {
    use hares_physics::kiva_2d::{
        ENERGYPLUS_SOIL_DENSITY_KG_M3, ENERGYPLUS_SOIL_SPECIFIC_HEAT_J_KG_K,
        ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K,
    };

    assert_eq!(
        ENERGYPLUS_SOIL_DENSITY_KG_M3.to_bits(),
        1842.3_f64.to_bits()
    );
    assert_eq!(
        ENERGYPLUS_SOIL_SPECIFIC_HEAT_J_KG_K.to_bits(),
        418.7_f64.to_bits()
    );
    assert_eq!(
        ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K.to_bits(),
        771_371.01_f64.to_bits(),
        "1842.3 * 418.7 and 771,371.01 have the same binary64 representation"
    );
    assert_eq!(
        ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K,
        ENERGYPLUS_SOIL_DENSITY_KG_M3 * ENERGYPLUS_SOIL_SPECIFIC_HEAT_J_KG_K
    );

    let mut parity_config = slab_config(140.0, 50.0);
    parity_config.soil_volumetric_heat_capacity_j_m3_k =
        Some(ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K);
    let mut parity = GroundDomain2D::new(&parity_config).expect("parity domain");
    assert_eq!(
        parity.volumetric_heat_capacity_j_m3_k().to_bits(),
        771_371.01_f64.to_bits(),
        "the domain uses the pinned OpenStudio-HPXML BaseMaterial.Soil capacity and keeps \
         the configured conductivity"
    );
    assert_eq!(
        parity_config.soil_conductivity_w_m_k.to_bits(),
        SOIL_K_W_M_K.to_bits()
    );

    // The parity capacity is below the physical k / alpha default here, so the
    // soil responds faster to the same floor flux.
    let mut physical = GroundDomain2D::new(&slab_config(140.0, 50.0)).expect("physical domain");
    assert!(
        physical.volumetric_heat_capacity_j_m3_k() > 771_371.01,
        "the fixture's physical capacity must differ from the parity capacity"
    );
    let forcing = grade_forcing(5.0, 200.0, 3.0);
    for domain in [&mut physical, &mut parity] {
        domain
            .set_face_flux_w(FoundationFace::Floor, 500.0)
            .expect("floor flux");
        domain.advance(3_600.0, &forcing).expect("transient step");
    }
    let physical_top = physical.cell_temperature_c(0, 0).expect("top cell active") - 10.0;
    let parity_top = parity.cell_temperature_c(0, 0).expect("top cell active") - 10.0;
    assert!(
        parity_top.abs() > physical_top.abs(),
        "the lower parity capacity makes the soil respond faster: physical={physical_top}, \
         parity={parity_top}"
    );
}

#[test]
fn steady_solution_is_a_fixed_point_across_slab_basement_insulated_and_low_wind_cases() {
    let mut insulated_basement = basement_config(140.0, 50.0, 2.4);
    insulated_basement.insulation.whole_slab_r_m2_k_w = 0.9;
    insulated_basement.insulation.basement_wall_r_m2_k_w = 0.8;
    insulated_basement.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.2,
        r_m2_k_w: 0.6,
    });
    let cases = [
        (
            "slab",
            slab_config(140.0, 50.0),
            grade_forcing(5.0, 250.0, 3.0),
        ),
        (
            "basement",
            basement_config(140.0, 50.0, 2.4),
            grade_forcing(-2.0, 100.0, 2.0),
        ),
        (
            "insulated basement",
            insulated_basement,
            grade_forcing(8.0, 400.0, 1.0),
        ),
        (
            "low wind",
            slab_config(140.0, 50.0),
            GradeForcing {
                outdoor_air_temp_c: 5.0,
                sky_temp_c: -20.0,
                global_horizontal_solar_w_m2: 0.0,
                local_wind_speed_m_s: 0.05,
            },
        ),
    ];
    for (label, config, forcing) in cases {
        let mut domain = if config.below_grade_depth_m > 0.0 {
            basement_with_boundaries(&config, 21.0, 0.17, 0.13)
        } else {
            slab_with_boundaries(&config, 21.0, 0.17)
        };
        domain
            .solve_steady_state(&forcing)
            .unwrap_or_else(|err| panic!("{label}: first steady solve failed: {err}"));
        let first = domain.export_state();
        domain
            .solve_steady_state(&forcing)
            .unwrap_or_else(|err| panic!("{label}: second steady solve failed: {err}"));
        let second = domain.export_state();
        for (index, (first_t, second_t)) in first
            .cell_temperatures_c
            .iter()
            .zip(&second.cell_temperatures_c)
            .enumerate()
        {
            assert!(
                (first_t - second_t).abs() <= 1.0e-8,
                "{label}: steady cell {index} moved by {} on re-solve",
                (first_t - second_t).abs()
            );
        }
        for (first_t, second_t) in first
            .pending_interface_temperatures_c
            .iter()
            .zip(&second.pending_interface_temperatures_c)
        {
            assert!(
                (first_t - second_t).abs() <= 1.0e-8,
                "{label}: pending interface temperature moved by {} on re-solve",
                (first_t - second_t).abs()
            );
        }
    }
}

#[test]
fn cached_step_factors_match_a_fresh_rebuild_across_timestep_and_boundary_modes() {
    let mut config = basement_config(140.0, 50.0, 2.4);
    config.insulation.whole_slab_r_m2_k_w = 0.3;
    config.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.5,
        r_m2_k_w: 0.5,
    });
    let floor_flux = FoundationFaceBoundary::Flux { heat_flow_w: 300.0 };
    let wall_flux = FoundationFaceBoundary::Flux { heat_flow_w: -80.0 };
    let floor_robin = FoundationFaceBoundary::Temperature {
        temperature_c: 20.0,
        surface_resistance_m2_k_w: 0.17,
    };
    let wall_robin = FoundationFaceBoundary::Temperature {
        temperature_c: 20.0,
        surface_resistance_m2_k_w: 0.13,
    };
    let steps = [
        (3_600.0, floor_flux, wall_flux),
        (3_600.0, floor_flux, wall_flux),
        (900.0, floor_flux, wall_flux),
        (900.0, floor_robin, wall_flux),
        (900.0, floor_robin, wall_robin),
        (900.0, floor_robin, wall_robin),
        (1_800.0, floor_flux, wall_robin),
        (1_800.0, floor_flux, wall_robin),
    ];
    let mut cached = GroundDomain2D::new(&config).expect("valid cached domain");
    for (step_index, (dt_s, floor_boundary, wall_boundary)) in steps.into_iter().enumerate() {
        let forcing = grade_forcing(2.0 + step_index as f64, 200.0, 3.0);
        cached
            .set_face_boundary(FoundationFace::Floor, floor_boundary)
            .expect("cached floor boundary");
        cached
            .set_face_boundary(FoundationFace::Wall, wall_boundary)
            .expect("cached wall boundary");
        let before_state = cached.export_state();
        let before_energy = cached.stored_energy_j();
        let outcome = cached
            .advance(dt_s, &forcing)
            .expect("cached step succeeds");
        let change_j = cached.stored_energy_j() - before_energy;
        let scale = change_j
            .abs()
            .max(outcome.net_boundary_energy_j.abs())
            .max(1.0);
        assert!(
            (change_j - outcome.net_boundary_energy_j).abs() <= 1.0e-6 + 1.0e-9 * scale,
            "step {step_index}: storage change {change_j} != boundary energy {}",
            outcome.net_boundary_energy_j
        );

        let mut rebuilt = GroundDomain2D::new(&config).expect("valid rebuilt domain");
        rebuilt
            .restore_state(&before_state)
            .expect("restore pre-step state");
        rebuilt
            .set_face_boundary(FoundationFace::Floor, floor_boundary)
            .expect("rebuilt floor boundary");
        rebuilt
            .set_face_boundary(FoundationFace::Wall, wall_boundary)
            .expect("rebuilt wall boundary");
        let rebuilt_outcome = rebuilt
            .advance(dt_s, &forcing)
            .expect("rebuilt step succeeds");
        assert_eq!(
            cached.export_state(),
            rebuilt.export_state(),
            "step {step_index}: cached factors diverged from a fresh rebuild"
        );
        assert_eq!(
            outcome.net_boundary_energy_j.to_bits(),
            rebuilt_outcome.net_boundary_energy_j.to_bits(),
            "step {step_index}: cached boundary energy diverged from a fresh rebuild"
        );
    }
}

#[test]
fn steady_solution_is_an_adi_fixed_point_across_boundary_modes() {
    let mut insulated_slab = slab_config(140.0, 50.0);
    insulated_slab.insulation.whole_slab_r_m2_k_w = 0.4;
    insulated_slab.insulation.under_slab_horizontal_insulation = Some(SlabEdgeInsulation {
        extent_m: 0.8,
        r_m2_k_w: 0.7,
    });
    let mut insulated_basement = basement_config(140.0, 50.0, 2.4);
    insulated_basement.insulation.whole_slab_r_m2_k_w = 0.3;
    insulated_basement.insulation.basement_wall_r_m2_k_w = 0.6;
    insulated_basement.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.5,
        r_m2_k_w: 0.5,
    });
    let floor_robin = FoundationFaceBoundary::Temperature {
        temperature_c: 21.0,
        surface_resistance_m2_k_w: 0.17,
    };
    let wall_robin = FoundationFaceBoundary::Temperature {
        temperature_c: 21.0,
        surface_resistance_m2_k_w: 0.13,
    };
    let cases = [
        (
            "insulated slab Robin",
            insulated_slab,
            floor_robin,
            FoundationFaceBoundary::default(),
        ),
        (
            "insulated basement Robin",
            insulated_basement,
            floor_robin,
            wall_robin,
        ),
        (
            "insulated basement flux",
            insulated_basement,
            FoundationFaceBoundary::Flux { heat_flow_w: 300.0 },
            FoundationFaceBoundary::Flux { heat_flow_w: -80.0 },
        ),
    ];
    for (label, config, floor_boundary, wall_boundary) in cases {
        let forcing = grade_forcing(4.0, 225.0, 2.5);
        let mut domain = GroundDomain2D::new(&config).expect("valid fixed-point domain");
        domain
            .set_face_boundary(FoundationFace::Floor, floor_boundary)
            .expect("floor boundary");
        if config.below_grade_depth_m > 0.0 {
            domain
                .set_face_boundary(FoundationFace::Wall, wall_boundary)
                .expect("wall boundary");
        }
        domain
            .solve_steady_state(&forcing)
            .unwrap_or_else(|err| panic!("{label}: steady solve failed: {err}"));
        let steady = domain.export_state();
        let steady_energy_j = domain.stored_energy_j();
        for dt_s in [60.0, 900.0, 86_400.0] {
            let foundation_rate_w = domain
                .face_heat_flow_w(FoundationFace::Floor)
                .expect("floor heat flow")
                .abs()
                + if config.below_grade_depth_m > 0.0 {
                    domain
                        .face_heat_flow_w(FoundationFace::Wall)
                        .expect("wall heat flow")
                        .abs()
                } else {
                    0.0
                };
            let energy_tolerance_j = 1.0e-6 + 1.0e-9 * dt_s * (foundation_rate_w + 1.0);
            let outcome = domain
                .advance(dt_s, &forcing)
                .unwrap_or_else(|err| panic!("{label}: ADI step at {dt_s} s failed: {err}"));
            let advanced = domain.export_state();
            for (cell, (&actual, &expected)) in advanced
                .cell_temperatures_c
                .iter()
                .zip(&steady.cell_temperatures_c)
                .enumerate()
            {
                assert!(
                    (actual - expected).abs() <= 2.0e-8,
                    "{label}: cell {cell} moved by {} K at {dt_s} s",
                    (actual - expected).abs()
                );
            }
            let storage_change_j = domain.stored_energy_j() - steady_energy_j;
            assert!(
                storage_change_j.abs() <= energy_tolerance_j,
                "{label}: stored energy changed by {storage_change_j} J at {dt_s} s, tolerance {energy_tolerance_j} J"
            );
            assert!(
                outcome.net_boundary_energy_j.abs() <= energy_tolerance_j,
                "{label}: steady state exchanged {} J at {dt_s} s, tolerance {energy_tolerance_j} J",
                outcome.net_boundary_energy_j
            );
        }
    }
}

#[test]
fn vertical_edge_shorter_than_the_first_cell_matches_the_uninsulated_domain() {
    let config = basement_config(140.0, 50.0, 2.4);
    let mut short_edge = config;
    short_edge.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 0.01,
        r_m2_k_w: 1.5,
    });
    let forcing = grade_forcing(4.0, 200.0, 2.0);
    let mut baseline = basement_with_boundaries(&config, 21.0, 0.17, 0.13);
    let mut insulated = basement_with_boundaries(&short_edge, 21.0, 0.17, 0.13);

    for domain in [&mut baseline, &mut insulated] {
        domain
            .solve_steady_state(&forcing)
            .expect("steady solve with no vertical-edge cell centres");
        domain
            .advance(900.0, &forcing)
            .expect("ADI step with no vertical-edge cell centres");
    }
    assert_eq!(
        insulated.export_state(),
        baseline.export_state(),
        "an edge ending before the first below-floor cell centre must not index empty row factors"
    );
}

#[test]
fn single_row_mesh_solves_and_steps_when_all_exceptional_rows_coincide() {
    let mut config = slab_config(140.0, 50.0);
    config.mesh.minimum_cell_size_m = 40.0;
    let forcing = grade_forcing(4.0, 200.0, 2.0);
    let mut domain = slab_with_boundaries(&config, 21.0, 0.17);
    assert_eq!(domain.nz(), 1, "precondition: one exceptional mesh row");

    domain
        .solve_steady_state(&forcing)
        .expect("single-row steady solve");
    domain
        .advance(900.0, &forcing)
        .expect("single-row ADI step");
    assert!(
        domain
            .export_state()
            .cell_temperatures_c
            .iter()
            .all(|temperature| temperature.is_finite()),
        "the coincident top, floor and bottom row must be solved exactly once"
    );
}
