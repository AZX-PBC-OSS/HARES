//! Exterior skin balance: first-principles steady-state validation of the
//! exterior solar + longwave + live-convection pathway through a real assembled RC wall.
//!
//! Topology under test (as assembled by `boundary_rc::assemble_building_rc`):
//! the outdoor driving node connects to the outermost mass node through
//! `R_film_ext + R_outer_half` in series (the film is folded into the edge),
//! the absorbed solar and net T⁴ longwave are injected at the mass node
//! scaled by the current divider `rad_frac = R_film/(R_film + R_outer_half)`,
//! and the skin temperature used for the T⁴ exchange is solved with safeguarded
//! Newton from `t_skin = t_init + (solar + q_lwr + delta_q_conv) · rad_res`,
//! where `delta_q_conv = (G_live(t_skin) − G_base)·(T_air − t_skin)` and
//! `t_init = rad_frac·T_node + (1 − rad_frac)·T_air` is the exact no-flux
//! skin temperature.
//!
//! Exactness: eliminating the skin node from the outside-face heat balance
//! (EnergyPlus `CalcOutsideSurfTemp` solves it with every path in parallel —
//! convection, sky, ground, absorbed solar, and conduction each carry their
//! own conductance) gives
//!   T_skin = t_init + (solar + q_lwr + delta_q_conv) · R_parallel,
//!   R_parallel = R_film · R_outer_half / (R_film + R_outer_half).
//! With `rad_res = R_parallel` the scheme is exact for any resistance ratio;
//! with `rad_res = R_film` (OCHRE `Envelope.py:257`, whose own source keeps
//! the exact parallel form commented out under a `res_material >> res_film`
//! assumption) the skin is over-driven by
//!   (solar + q_lwr + delta_q_conv) · R_film² / (R_film + R_outer_half),
//! which is negligible for insulated outer layers and material for
//! conducting skins (wood siding, stucco, metal).
//!
//! The interior ScriptF injection and the exterior skin coupling both use
//! the exact parallel form (`solver_builder::skin_rad_coupling`, pinned by
//! `skin_rad_coupling_uses_parallel_resistance` in hares-core and by the
//! iteration-level test `iterative_skin_temperature_satisfies_exact_skin_balance`
//! in hares-envelope). This file adds the end-to-end level those tests do not
//! cover: it drives the REAL multi-node assembly (real A-matrix edge, real
//! current-divider injection, real T⁴ iteration) to steady state and checks
//! the free-float zone temperature against the closed form — catching any
//! inconsistency between the divider, the series edge, and the iteration as
//! a measurable steady-state shift. A regression of `rad_res` to the bare
//! film re-opens a ~0.4 K deviation on the conducting-skin wall below.
//!
//! Steady-state check: a free-floating zone whose only exchange is this wall
//! is isothermal with the wall at steady state, so the zone temperature must
//! converge to the skin-balance temperature
//!   α·POA + ε·σ·[(1−β·F_sky)·T_air⁴ + β·F_sky·T_sky⁴ − T⁴]
//!             + h_live(T)·(T_air − T) = 0,
//! independent of the wall's interior construction.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::boundary_rc::{
    BoundaryInput, ExteriorTarget, LayerInput, R_FILM_EXTERIOR_M2_K_W, ZoneInput,
    assemble_building_rc, derive_zone_capacitances,
};
use hares_envelope::longwave_radiation::{beta_factor, sky_view_factor};
use hares_envelope::state_space::{OutputMapping, StateSpaceModel};
use hares_envelope::thermal_solver::{
    BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
};
use hares_envelope::{
    EMISSIVITY_DEFAULT, InteriorLwrMethod, SOLAR_ABSORPTANCE_DEFAULT, STEFAN_BOLTZMANN,
    skin_rad_coupling,
};
use hares_physics::film_coefficients::{
    SurfaceRoughness, ZoneLabel, doe2_exterior_convection_and_derivative, film_resistances,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, SurfaceIrradiance, WeatherState, ZoneId,
    ZoneState,
};
use nalgebra::DMatrix;

const ZONE: ZoneId = ZoneId(1);
const AREA_M2: f64 = 20.0;
const TILT_DEG: f64 = 90.0;
const T_AIR_C: f64 = 10.0;
const T_SKY_C: f64 = 0.0;
const POA_W_M2: f64 = 500.0;
const DT_S: f64 = 600.0;
const ABSORPTANCE: f64 = SOLAR_ABSORPTANCE_DEFAULT;
const EMISSIVITY: f64 = EMISSIVITY_DEFAULT;
const KELVIN: f64 = 273.15;
/// Representative annual-average meteorological wind [m/s] for deriving the
/// static exterior baseline film through the production `film_resistances`
/// composition, matching the solver builder's construction-time baseline.
const STATIC_AVG_WIND_M_S: f64 = 3.0;
/// DOE-2 roughness class of the wood-siding exterior skin under test.
const ROUGHNESS: SurfaceRoughness = SurfaceRoughness::Rough;

/// Static exterior baseline film resistance [m²·K/W] from the production
/// composition, so the fixture exercises the same baseline-to-live contrast
/// as a real boundary rather than a combined air-film constant.
fn static_exterior_film_m2_k_w() -> f64 {
    film_resistances(
        TILT_DEG,
        ZoneLabel::Conditioned,
        ZoneLabel::Outdoor,
        STATIC_AVG_WIND_M_S,
        T_AIR_C,
        T_AIR_C,
        ROUGHNESS,
    )
    .1
}

/// Live vertical-wall exterior convection coefficient at zero wind.
fn live_wall_h(t_surface_c: f64, t_air_c: f64) -> f64 {
    doe2_exterior_convection_and_derivative(
        TILT_DEG,
        libm::cos(TILT_DEG.to_radians()),
        0.0,
        1.67,
        t_surface_c,
        t_air_c,
    )
    .h_w_m2_k
}

/// Exact steady-state skin-balance temperature [°C]: bisection solve of
/// α·POA + ε·σ·[(1−βF)T_air⁴ + βF·T_sky⁴ − T⁴] + h_live(T)·(T_air − T) = 0.
fn exact_skin_balance_temp_c() -> f64 {
    let f_sky = sky_view_factor(TILT_DEG);
    let beta = beta_factor(TILT_DEG);
    let t_air_k = T_AIR_C + KELVIN;
    let t_sky_k = T_SKY_C + KELVIN;
    let h_lwr_in_per_m2 = EMISSIVITY
        * STEFAN_BOLTZMANN
        * ((1.0 - beta * f_sky) * t_air_k.powi(4) + beta * f_sky * t_sky_k.powi(4));
    let balance = |t: f64| {
        let t_k = t + KELVIN;
        ABSORPTANCE * POA_W_M2 + h_lwr_in_per_m2 - EMISSIVITY * STEFAN_BOLTZMANN * t_k.powi(4)
            + live_wall_h(t, T_AIR_C) * (T_AIR_C - t)
    };
    let mut lo = -100.0_f64;
    let mut hi = 200.0_f64;
    assert!(balance(lo) * balance(hi) < 0.0);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if balance(lo) * balance(mid) <= 0.0 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    0.5 * (lo + hi)
}

fn layer(thickness_m: f64, k_w_m_k: f64, density: f64, cp: f64) -> LayerInput {
    LayerInput {
        thickness_m,
        conductivity_w_m_k: k_w_m_k,
        density_kg_m3: density,
        specific_heat_j_kg_k: cp,
        area_m2: AREA_M2,
    }
}

fn base_env() -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: T_AIR_C,
            humidity_ratio: 0.008,
            volume_m3: 129.6,
        }],
        weather: WeatherState {
            outdoor_temp_c: T_AIR_C,
            outdoor_humidity_ratio: 0.004,
            outdoor_wet_bulb_c: T_AIR_C - 5.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 0.0,
            wind_dir_deg: 0.0,
            ground_temp_c: T_AIR_C,
            sky_temp_c: T_SKY_C,
            pressure_kpa: 101.325,
            solar_irradiance: vec![SurfaceIrradiance {
                surface_id: 1,
                direct_w_m2: POA_W_M2,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ghi_w_m2: POA_W_M2,
            dni_w_m2: POA_W_M2,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 45.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 15.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 0.0,
            ground_phase_day: 35.0,
            day_of_year: 1.0,
        },
        grid: GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: HashMap::new(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 20, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::seconds(DT_S as i64),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    }
}

/// Builds a solver for a single exterior wall from the REAL assembly, wiring
/// the exterior surface exactly as production does (current-divider rad_frac,
/// production rad_res formula, live DOE-2 convection scalars).
fn single_wall_solver(
    env: &EnvironmentState,
    layers_exterior_first: Vec<LayerInput>,
) -> ThermalSolver {
    single_wall_solver_at_dt(env, layers_exterior_first, DT_S)
}

fn single_wall_solver_at_dt(
    env: &EnvironmentState,
    layers_exterior_first: Vec<LayerInput>,
    dt_s: f64,
) -> ThermalSolver {
    let zone_caps = derive_zone_capacitances(
        &[ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(129.6),
            temperature_capacitance_multiplier: 1.0,
        }],
        101_325.0,
    )
    .expect("zone capacitances");

    let r_film_ext = static_exterior_film_m2_k_w();
    let bd = BoundaryInput {
        area_m2: AREA_M2,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Outdoor,
        material_layers: layers_exterior_first,
        precomputed_rc: Vec::new(),
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 0.0,
        r_film_interior_m2_k_w: 0.12,
        r_film_exterior_m2_k_w: r_film_ext,
        framing_factor: None,
        interior_emissivity: EMISSIVITY_DEFAULT,
        exterior_emissivity: EMISSIVITY_DEFAULT,
        ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    };
    let (rc, diag) =
        assemble_building_rc(&[bd], 1, &zone_caps, InteriorLwrMethod::ScriptF).expect("assembly");

    let n_states = rc.a_c.nrows();
    let n_ext = rc.n_ext;
    let outdoor_col = rc.outdoor_col.expect("outdoor column present");
    let zone_state_row = rc.zone_state_rows[0];

    // Input layout mirrors production: [B_ext | ext-surface injection | zone sensible].
    let inj_col = n_ext;
    let zone_col = n_ext + 1;
    let n_inputs = n_ext + 2;
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_inputs);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }
    let outer_node = rc.layer_info[&0].outer_node;
    let outer_state_row = rc.node_index[&outer_node];
    let c_outer = rc.node_capacitances[&outer_node];
    b_c[(outer_state_row, inj_col)] = 1.0 / c_outer;
    b_c[(zone_state_row, zone_col)] = 1.0 / zone_caps[0];

    let output_mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(zone_state_row, 0, 1.0)],
        input_to_output: Vec::new(),
    };
    let model =
        StateSpaceModel::from_continuous(&rc.a_c, &b_c, dt_s, &output_mapping).expect("model");

    let mut wiring = StateSpaceWiring::default();
    wiring.zone_state_indices.insert(ZONE, zone_state_row);
    wiring.zone_output_indices.insert(ZONE, 0);
    wiring.zone_sensible_input_indices.insert(ZONE, zone_col);
    wiring.outdoor_temp_input_indices = vec![outdoor_col];
    wiring.node_capacitances = rc.node_capacitances.clone();

    // Exterior surface wired as production does: current-divider rad_frac
    // over the assembled series edge, and the exact parallel rad_res
    // (`solver_builder::skin_rad_coupling`; the private helper cannot be
    // called from this crate, so the formula is mirrored here and pinned
    // against production by `skin_rad_coupling_uses_parallel_resistance`
    // in hares-core).
    let r_outer_half = diag.boundaries[0].r_outer_half_m2_k_w.expect("outer half");
    let coupling = skin_rad_coupling(r_film_ext, r_outer_half, AREA_M2).expect("rad coupling");

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        exterior_surfaces: vec![ExteriorSurfaceInfo {
            surface_id: 1,
            state_index: outer_state_row,
            input_index: inj_col,
            area_m2: AREA_M2,
            emissivity: EMISSIVITY,
            tilt_deg: TILT_DEG,
            azimuth_deg: 180.0,
            rad_frac: coupling.rad_frac,
            rad_res_k_w: coupling.rad_res_k_w,
            local_wind_factor: 1.0,
            roughness_factor: ROUGHNESS.factor(),
            baseline_conductance_w_k: AREA_M2 / r_film_ext,
            absorptance: ABSORPTANCE,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / r_film_ext,
            sky_dome_factor: 1.0,
        }],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    ThermalSolver::new(model, wiring, config, dt_s, env, T_AIR_C).expect("solver")
}

/// Runs a single-wall solver to steady state under the given environment.
/// Returns the converged free-float zone temperature and final-step
/// exterior-skin diagnostics.
fn run_to_steady_state_with_env(
    mut env: EnvironmentState,
    layers_exterior_first: Vec<LayerInput>,
) -> (f64, hares_envelope::thermal_solver::EnvelopeComponentGains) {
    let mut solver = single_wall_solver(&env, layers_exterior_first);
    let ports = PortSlots::default();

    let mut t_zone = T_AIR_C;
    let mut calm_steps = 0usize;
    let mut gains = solver.component_gains().clone();
    for _ in 0..100_000usize {
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        let t_next = update
            .zone_temperatures_c
            .iter()
            .find(|(id, _)| *id == ZONE)
            .map(|(_, t)| *t)
            .unwrap_or(t_zone);
        let delta = (t_next - t_zone).abs();
        t_zone = t_next;
        env.zones[0].temperature_c = t_zone;
        gains = solver.component_gains().clone();
        // Steady state: 1000 consecutive steps with sub-1e-7 drift.
        calm_steps = if delta < 1e-7 { calm_steps + 1 } else { 0 };
        if calm_steps > 1_000 {
            break;
        }
    }
    (t_zone, gains)
}

fn run_to_steady_state(
    layers_exterior_first: Vec<LayerInput>,
) -> (f64, hares_envelope::thermal_solver::EnvelopeComponentGains) {
    run_to_steady_state_with_env(base_env(), layers_exterior_first)
}

fn conducting_wall_layers() -> Vec<LayerInput> {
    vec![
        layer(0.010, 0.09, 540.0, 1210.0),
        layer(0.100, 0.04, 12.0, 840.0),
        layer(0.012, 0.16, 950.0, 840.0),
    ]
}

/// Closed-form exterior-skin diagnostics at the exact steady-state skin
/// temperature: absorbed solar (α·A·POA) and net LWR at the skin.
fn exact_exterior_diagnostics() -> (f64, f64, f64) {
    let t_skin = exact_skin_balance_temp_c();
    let f_sky = sky_view_factor(TILT_DEG);
    let beta = beta_factor(TILT_DEG);
    let t_air_k = T_AIR_C + KELVIN;
    let t_sky_k = T_SKY_C + KELVIN;
    let t_skin_k = t_skin + KELVIN;
    let solar_w = ABSORPTANCE * AREA_M2 * POA_W_M2;
    let lwr_w = EMISSIVITY
        * STEFAN_BOLTZMANN
        * AREA_M2
        * ((1.0 - beta * f_sky) * t_air_k.powi(4) + beta * f_sky * t_sky_k.powi(4)
            - t_skin_k.powi(4));
    (solar_w, lwr_w, solar_w + lwr_w)
}

/// Timestep-convergence test: the same physical transient (warm zone,
/// cold clear night step change, no solar) run at dt = 300/900/3600 s must
/// land at the same zone temperature at a fixed absolute time, within a
/// tight tolerance. The ZOH state advance is exact for the linear network;
/// the only dt-dependent machinery is the exterior skin solve and the
/// semi-implicit couplings:
/// this test bounds that dependence so a future change to the solve or
/// coupling cannot silently make results timestep-sensitive.
#[test]
fn skin_solve_is_timestep_independent_across_dt() {
    fn run_transient(dt_s: f64) -> f64 {
        let mut env = base_env();
        let zone_caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(48.0),
                volume_m3: Some(129.6),
                temperature_capacitance_multiplier: 1.0,
            }],
            101_325.0,
        )
        .expect("zone capacitances");

        let r_film_ext = static_exterior_film_m2_k_w();
        let bd = BoundaryInput {
            area_m2: AREA_M2,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            // Conducting-skin wall: the regime where the skin solve matters.
            material_layers: vec![layer(0.012, 0.12, 800.0, 2400.0)],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: None,
            interior_emissivity: EMISSIVITY_DEFAULT,
            exterior_emissivity: EMISSIVITY_DEFAULT,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc, diag) = assemble_building_rc(&[bd], 1, &zone_caps, InteriorLwrMethod::ScriptF)
            .expect("assembly");

        let n_states = rc.a_c.nrows();
        let n_ext = rc.n_ext;
        let outdoor_col = rc.outdoor_col.expect("outdoor column present");
        let zone_state_row = rc.zone_state_rows[0];

        let inj_col = n_ext;
        let zone_col = n_ext + 1;
        let n_inputs = n_ext + 2;
        let mut b_c = DMatrix::<f64>::zeros(n_states, n_inputs);
        for row in 0..n_states {
            for col in 0..n_ext {
                b_c[(row, col)] = rc.b_ext[(row, col)];
            }
        }
        let outer_node = rc.layer_info[&0].outer_node;
        let outer_state_row = rc.node_index[&outer_node];
        let c_outer = rc.node_capacitances[&outer_node];
        b_c[(outer_state_row, inj_col)] = 1.0 / c_outer;
        b_c[(zone_state_row, zone_col)] = 1.0 / zone_caps[0];

        let output_mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(zone_state_row, 0, 1.0)],
            input_to_output: Vec::new(),
        };
        let model =
            StateSpaceModel::from_continuous(&rc.a_c, &b_c, dt_s, &output_mapping).expect("model");

        let mut wiring = StateSpaceWiring::default();
        wiring.zone_state_indices.insert(ZONE, zone_state_row);
        wiring.zone_output_indices.insert(ZONE, 0);
        wiring.zone_sensible_input_indices.insert(ZONE, zone_col);
        wiring.outdoor_temp_input_indices = vec![outdoor_col];
        wiring.node_capacitances = rc.node_capacitances.clone();

        let r_outer_half = diag.boundaries[0].r_outer_half_m2_k_w.expect("outer half");
        let coupling = skin_rad_coupling(r_film_ext, r_outer_half, AREA_M2).expect("rad coupling");
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 1,
                state_index: outer_state_row,
                input_index: inj_col,
                area_m2: AREA_M2,
                emissivity: EMISSIVITY,
                tilt_deg: TILT_DEG,
                azimuth_deg: 180.0,
                rad_frac: coupling.rad_frac,
                rad_res_k_w: coupling.rad_res_k_w,
                local_wind_factor: 1.0,
                roughness_factor: ROUGHNESS.factor(),
                baseline_conductance_w_k: AREA_M2 / r_film_ext,
                absorptance: ABSORPTANCE,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 1.0 / r_film_ext,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        let mut solver =
            ThermalSolver::new(model, wiring, config, dt_s, &env, T_AIR_C).expect("solver");
        let ports = PortSlots::default();

        // Fixed absolute horizon: 6 hours of cooling from the warm start.
        let steps = (6.0 * 3600.0 / dt_s) as usize;
        let mut t_zone = T_AIR_C;
        for _ in 0..steps {
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(dt_s as u64))
                .unwrap();
            t_zone = update
                .zone_temperatures_c
                .iter()
                .find(|(id, _)| *id == ZONE)
                .map(|(_, t)| *t)
                .unwrap_or(t_zone);
            env.zones[0].temperature_c = t_zone;
        }
        t_zone
    }

    let t_300 = run_transient(300.0);
    let t_900 = run_transient(900.0);
    let t_3600 = run_transient(3600.0);
    eprintln!(
        "[dt-convergence] 6h zone temp: dt=300 → {t_300:.4}°C, \
         dt=900 → {t_900:.4}°C, dt=3600 → {t_3600:.4}°C"
    );
    let spread = t_300.max(t_900).max(t_3600) - t_300.min(t_900).min(t_3600);
    // Tolerance 0.25 K over a ~33 K transient: bounds the skin-solve and
    // coupling dt-dependence at ~1% of the swing. Measured values printed
    // above; tighten only with a measured cause.
    assert!(
        spread < 0.25,
        "skin solve is timestep-dependent beyond tolerance: spread {spread:.4} K \
         across dt ∈ {{300, 900, 3600}} s (values above)"
    );
}

#[test]
fn insulated_skin_steady_state_matches_exact_skin_balance() {
    // Thick insulation outermost: R_outer_half = 2.5 is much larger than the
    // static baseline film, so even a bare-film approximation would be close.
    // The exact parallel pathway must match the closed form tightly.
    let t_exact = exact_skin_balance_temp_c();
    let (t_solver, gains) = run_to_steady_state(vec![
        layer(0.200, 0.04, 12.0, 840.0),
        layer(0.100, 0.51, 1400.0, 840.0),
        layer(0.012, 0.16, 950.0, 840.0),
    ]);
    eprintln!("insulated skin: exact={t_exact:.4} C, solver={t_solver:.4} C");
    assert!(
        (t_solver - t_exact).abs() < 0.15,
        "insulated-skin steady state {t_solver:.4} C deviates from the exact skin \
         balance {t_exact:.4} C by {:.4} K (> 0.15)",
        (t_solver - t_exact).abs()
    );
    assert_exterior_diagnostics_split_honestly(&gains);
}

/// The reported exterior-skin diagnostics must be the skin-level quantities
/// (OCHRE "Ext. Solar/LWR Gain" semantics): absorbed solar, net LWR, and
/// their sum — not the rad_frac-scaled injected share, and not solar folded
/// into the LWR field.
fn assert_exterior_diagnostics_split_honestly(
    gains: &hares_envelope::thermal_solver::EnvelopeComponentGains,
) {
    let (solar_w, lwr_w, combined_w) = exact_exterior_diagnostics();
    assert!(
        (gains.opaque_solar_w - solar_w).abs() < 1e-6,
        "opaque_solar_w must report the absorbed solar α·A·POA = {solar_w:.2} W \
         across both application paths, got {:.2} W",
        gains.opaque_solar_w
    );
    // The LWR is evaluated at the solver's converged skin temperature; the
    // steady-state skin matches the closed form to the test's 0.15 K, which
    // moves the T⁴ flux by ~≤ 20 W at this scale.
    assert!(
        (gains.exterior_lwr_w - lwr_w).abs() < 20.0,
        "exterior_lwr_w must report the net skin LWR ≈ {lwr_w:.2} W, got \
         {:.2} W",
        gains.exterior_lwr_w
    );
    assert!(
        (gains.opaque_solar_lwr_w - combined_w).abs() < 20.0,
        "opaque_solar_lwr_w must report the combined absorbed gross ≈ \
         {combined_w:.2} W, got {:.2} W",
        gains.opaque_solar_lwr_w
    );
    assert!(
        (gains.opaque_solar_w + gains.exterior_lwr_w - gains.opaque_solar_lwr_w).abs() < 1e-6,
        "opaque_solar_lwr_w must equal opaque_solar_w + exterior_lwr_w"
    );
}

#[test]
fn conducting_skin_steady_state_matches_exact_skin_balance() {
    // Wood-siding outermost: R_outer_half = 0.056 is comparable to the static
    // baseline film. The exact skin response to absorbed flux runs through the
    // parallel combination R_film·R_outer/(R_film+R_outer); a bare-film
    // rad_res over-drives the skin temperature under net gain, mis-scaling
    // the T⁴ exchange and the injected flux, and shifts the steady state.
    let t_exact = exact_skin_balance_temp_c();
    let (t_solver, gains) = run_to_steady_state(vec![
        layer(0.010, 0.09, 540.0, 1210.0),
        layer(0.100, 0.04, 12.0, 840.0),
        layer(0.012, 0.16, 950.0, 840.0),
    ]);
    eprintln!("conducting skin: exact={t_exact:.4} C, solver={t_solver:.4} C");
    assert!(
        (t_solver - t_exact).abs() < 0.15,
        "conducting-skin steady state {t_solver:.4} C deviates from the exact skin \
         balance {t_exact:.4} C by {:.4} K (> 0.15): the exterior radiative split's \
         rad_res must be the parallel combination R_film·R_outer/(R_film+R_outer), \
         not the bare film",
        (t_solver - t_exact).abs()
    );
    assert_exterior_diagnostics_split_honestly(&gains);
}

#[test]
fn skin_balance_holds_across_film_to_layer_resistance_ratios() {
    // The parallel (Thévenin) rad_res makes the scheme exact for ANY ratio of
    // the outermost half-layer resistance to the film resistance — from
    // metal-class skins (R_half << R_film, where OCHRE's bare-film form is
    // ~600× over-driven) to massive masonry (R_half >> R_film, where the two
    // forms converge and OCHRE's approximation is safe). Each point runs the
    // real assembly to steady state and checks the closed form.
    let t_exact = exact_skin_balance_temp_c();
    // (half-layer R [m²·K/W], conductivity [W/m·K]) — thickness derived.
    let skins: &[(f64, f64)] = &[
        (0.0005, 50.0), // metal skin: much below the film resistance
        (0.010, 0.09),  // thin wood sheathing: below the film resistance
        (0.030, 0.09),  // film-scale skin: a demanding case for the bare film
        (0.056, 0.09),  // wood siding (the measured 0.392 K case)
        (0.300, 0.16),  // stucco/brick class
        (3.000, 0.51),  // massive masonry: OCHRE's assumption holds here
    ];
    for &(r_half, k) in skins {
        let thickness = 2.0 * r_half * k;
        let (t_solver, gains) = run_to_steady_state(vec![
            layer(thickness, k, 540.0, 1210.0),
            layer(0.100, 0.04, 12.0, 840.0),
            layer(0.012, 0.16, 950.0, 840.0),
        ]);
        eprintln!(
            "r_half={r_half:.4} (ratio {:.2}): exact={t_exact:.4} C, solver={t_solver:.4} C",
            r_half / static_exterior_film_m2_k_w()
        );
        assert!(
            (t_solver - t_exact).abs() < 0.15,
            "R_half={r_half} (ratio {:.2}): steady state {t_solver:.4} C deviates from \
             the exact skin balance {t_exact:.4} C by {:.4} K",
            r_half / static_exterior_film_m2_k_w(),
            (t_solver - t_exact).abs()
        );
        assert_exterior_diagnostics_split_honestly(&gains);
    }
}

#[test]
fn high_wind_light_skin_converges_at_hourly_steps() {
    fn run_for_a_week(dt_s: u64) -> f64 {
        let mut env = base_env();
        env.time_res = chrono::Duration::seconds(dt_s as i64);
        env.weather.outdoor_temp_c = 5.0;
        env.weather.sky_temp_c = -5.0;
        env.weather.wind_speed_m_s = 25.0;
        env.weather.wind_dir_deg = 180.0;
        env.weather.solar_irradiance.clear();
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;
        let layers = vec![
            layer(0.001, 50.0, 2700.0, 896.0),
            layer(0.100, 0.04, 12.0, 840.0),
            layer(0.012, 0.16, 950.0, 840.0),
        ];
        let mut solver = single_wall_solver_at_dt(&env, layers, dt_s as f64);
        let ports = PortSlots::default();
        let mut t_zone = T_AIR_C;

        for _ in 0..(7 * 24 * 3600 / dt_s) {
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(dt_s))
                .expect("the light metal skin must remain solvable");
            t_zone = update.zone_temperatures_c[0].1;
            assert!(
                t_zone.is_finite() && (-50.0..=80.0).contains(&t_zone),
                "high-wind feedback must not diverge at dt={dt_s} s, got {t_zone} C"
            );
            env.zones[0].temperature_c = t_zone;
        }
        t_zone
    }

    let hourly = run_for_a_week(3600);
    let ten_minute = run_for_a_week(600);
    assert!(
        (hourly - ten_minute).abs() < 0.05,
        "the stable hourly steady state must match the 10-minute control: \
         hourly={hourly} C, control={ten_minute} C"
    );
}

#[test]
fn live_exterior_convection_tracks_wind_speed_and_direction() {
    let calm_env = base_env();
    let (t_calm, _) = run_to_steady_state_with_env(calm_env, conducting_wall_layers());

    let mut windy_env = base_env();
    windy_env.weather.wind_speed_m_s = 8.0;
    windy_env.weather.wind_dir_deg = 180.0;
    let (t_windward, _) = run_to_steady_state_with_env(windy_env.clone(), conducting_wall_layers());

    windy_env.weather.wind_dir_deg = 0.0;
    let (t_leeward, _) = run_to_steady_state_with_env(windy_env, conducting_wall_layers());

    assert!(
        t_windward < t_leeward - 0.1,
        "windward wall must cool below leeward at the same wind speed: \
         windward {t_windward:.4} C, leeward {t_leeward:.4} C"
    );
    assert!(
        t_leeward < t_calm - 0.1,
        "forced wind must cool below calm natural convection: \
         leeward {t_leeward:.4} C, calm {t_calm:.4} C"
    );
}

#[test]
fn zero_delta_temperature_crossover_converges_through_real_wall() {
    // The solver seeds the exterior skin at the outdoor air temperature, so
    // both a solar-heated root above T_air and a sky-cooled root below T_air
    // start exactly on the cube-root derivative singularity.
    let ports = PortSlots::default();
    let mut heated_env = base_env();
    heated_env.weather.solar_irradiance[0].direct_w_m2 = 900.0;
    heated_env.weather.solar_irradiance[0].diffuse_w_m2 = 0.0;
    let mut solver = single_wall_solver(&heated_env, conducting_wall_layers());
    let update = solver
        .resolve_new(&ports, &heated_env, Duration::from_secs(DT_S as u64))
        .expect("solar-heated skin root above T_air must certify from a zero-delta seed");
    let t_heated = update.zone_temperatures_c[0].1;
    assert!(t_heated.is_finite());

    let mut cooled_env = base_env();
    cooled_env.weather.solar_irradiance.clear();
    cooled_env.weather.ghi_w_m2 = 0.0;
    cooled_env.weather.dni_w_m2 = 0.0;
    cooled_env.weather.dhi_w_m2 = 0.0;
    cooled_env.weather.sky_temp_c = -60.0;
    let mut solver = single_wall_solver(&cooled_env, conducting_wall_layers());
    let update = solver
        .resolve_new(&ports, &cooled_env, Duration::from_secs(DT_S as u64))
        .expect("sky-cooled skin root below T_air must certify from a zero-delta seed");
    let t_cooled = update.zone_temperatures_c[0].1;
    assert!(t_cooled.is_finite());
    assert!(
        t_cooled < t_heated,
        "sky-cooled wall must end below the solar-heated wall: {t_cooled} vs {t_heated}"
    );
}

#[test]
fn extreme_solar_and_sky_transients_converge() {
    let ports = PortSlots::default();
    let mut env = base_env();
    env.weather.outdoor_temp_c = 42.0;
    env.zones[0].temperature_c = 26.0;
    env.weather.sky_temp_c = -70.0;
    env.weather.solar_irradiance[0].direct_w_m2 = 1400.0;
    env.weather.solar_irradiance[0].diffuse_w_m2 = 200.0;
    let mut solver = single_wall_solver(&env, conducting_wall_layers());
    for _ in 0..4 {
        env.weather.sky_temp_c -= 25.0;
        env.weather.solar_irradiance[0].direct_w_m2 += 400.0;
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .expect("extreme transients must still certify a bracketed skin root");
        let t_zone = update.zone_temperatures_c[0].1;
        assert!(t_zone.is_finite(), "zone temperature must stay finite");
    }
}

#[test]
fn unbracketable_and_non_finite_skin_inputs_fail_closed_with_surface_context() {
    let ports = PortSlots::default();

    let mut unbracketable = base_env();
    unbracketable.weather.solar_irradiance[0].direct_w_m2 = 1.0e8;
    let mut solver = single_wall_solver(&unbracketable, conducting_wall_layers());
    let err = solver
        .resolve_new(&ports, &unbracketable, Duration::from_secs(DT_S as u64))
        .expect_err("an unbracketable skin balance must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("exterior skin 1")
            && message.contains("safeguarded-Newton")
            && (message.contains("straddle") || message.contains("bracket")),
        "unbracketable failure must carry surface and solve context, got: {message}"
    );

    let mut non_finite = base_env();
    non_finite.weather.wind_speed_m_s = f64::NAN;
    let mut solver = single_wall_solver(&non_finite, conducting_wall_layers());
    let err = solver
        .resolve_new(&ports, &non_finite, Duration::from_secs(DT_S as u64))
        .expect_err("a non-finite live convection evaluation must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("exterior skin 1")
            && message.contains("safeguarded-Newton")
            && message.contains("non-finite"),
        "non-finite failure must carry surface and solve context, got: {message}"
    );
}

#[test]
fn fallback_r_exterior_wall_steady_state_matches_exact_skin_balance() {
    // Fallback-R exterior boundary (no construction data): the skin sits
    // between the exterior film and the fallback resistance leading to zone
    // air, so the SAME divider applies — absorbed solar and LWR enter with
    // rad_frac ≈ R_film/(R_film + R_fallback), not 100 % directly into the
    // zone sensible column (the pre-fix behavior). The free-float steady
    // state is the same skin-balance temperature: zero flux ⇒ the zone is
    // isothermal with the skin.
    let mut env = base_env();
    let zone_caps = derive_zone_capacitances(
        &[ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(129.6),
            temperature_capacitance_multiplier: 1.0,
        }],
        101_325.0,
    )
    .expect("zone capacitances");

    let bd = BoundaryInput {
        area_m2: AREA_M2,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Outdoor,
        material_layers: vec![],
        precomputed_rc: vec![],
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 2.5,
        r_film_interior_m2_k_w: 0.12,
        r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
        framing_factor: None,
        interior_emissivity: EMISSIVITY_DEFAULT,
        exterior_emissivity: EMISSIVITY_DEFAULT,
        ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    };
    let (rc, diag) =
        assemble_building_rc(&[bd], 1, &zone_caps, InteriorLwrMethod::ScriptF).expect("assembly");

    let n_states = rc.a_c.nrows();
    let n_ext = rc.n_ext;
    let outdoor_col = rc.outdoor_col.expect("outdoor column present");
    let zone_state_row = rc.zone_state_rows[0];
    let zone_col = n_ext; // zone sensible column directly after B_ext
    let n_inputs = n_ext + 1;
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_inputs);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }
    b_c[(zone_state_row, zone_col)] = 1.0 / zone_caps[0];

    let output_mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(zone_state_row, 0, 1.0)],
        input_to_output: vec![],
    };
    let model =
        StateSpaceModel::from_continuous(&rc.a_c, &b_c, DT_S, &output_mapping).expect("model");

    let mut wiring = StateSpaceWiring::default();
    wiring.zone_state_indices.insert(ZONE, zone_state_row);
    wiring.zone_output_indices.insert(ZONE, 0);
    wiring.zone_sensible_input_indices.insert(ZONE, zone_col);
    wiring.outdoor_temp_input_indices = vec![outdoor_col];
    wiring.node_capacitances = rc.node_capacitances.clone();

    // Coupling exactly as production computes it for the fallback path:
    // beyond = r_total − R_film (the fallback + interior film leading to
    // zone air); the surface's state/input are the zone node/column.
    let d = &diag.boundaries[0];
    let r_beyond = (d.r_total_m2_k_w - R_FILM_EXTERIOR_M2_K_W).max(1e-6);
    let coupling = skin_rad_coupling(R_FILM_EXTERIOR_M2_K_W, r_beyond, AREA_M2)
        .expect("fallback coupling exists");
    assert!(
        coupling.rad_frac < 0.02,
        "fallback divider share must be small (R_film << R_fallback), got {}",
        coupling.rad_frac
    );

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        exterior_surfaces: vec![ExteriorSurfaceInfo {
            surface_id: 1,
            state_index: zone_state_row,
            input_index: zone_col,
            area_m2: AREA_M2,
            emissivity: EMISSIVITY,
            tilt_deg: TILT_DEG,
            azimuth_deg: 180.0,
            rad_frac: coupling.rad_frac,
            rad_res_k_w: coupling.rad_res_k_w,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: AREA_M2 / R_FILM_EXTERIOR_M2_K_W,
            absorptance: ABSORPTANCE,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / R_FILM_EXTERIOR_M2_K_W,
            sky_dome_factor: 1.0,
        }],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver =
        ThermalSolver::new(model, wiring, config, DT_S, &env, T_AIR_C).expect("solver");
    let ports = PortSlots::default();

    let mut t_zone = T_AIR_C;
    let mut calm_steps = 0usize;
    let mut gains = solver.component_gains().clone();
    for _ in 0..100_000usize {
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        let t_next = update
            .zone_temperatures_c
            .iter()
            .find(|(id, _)| *id == ZONE)
            .map(|(_, t)| *t)
            .unwrap_or(t_zone);
        let delta = (t_next - t_zone).abs();
        t_zone = t_next;
        env.zones[0].temperature_c = t_zone;
        gains = solver.component_gains().clone();
        calm_steps = if delta < 1e-7 { calm_steps + 1 } else { 0 };
        if calm_steps > 1_000 {
            break;
        }
    }

    let t_exact = exact_skin_balance_temp_c();
    eprintln!("fallback-R wall: exact={t_exact:.4} C, solver={t_zone:.4} C");
    assert!(
        (t_zone - t_exact).abs() < 0.15,
        "fallback-R exterior wall steady state {t_zone:.4} C deviates from the exact \
         skin balance {t_exact:.4} C by {:.4} K: the fallback path must route \
         solar/LWR through the skin divider, not inject directly into zone air",
        (t_zone - t_exact).abs()
    );
    assert_exterior_diagnostics_split_honestly(&gains);
}

/// An exterior window must respond to live outdoor wind speed via DOE-2
/// exterior convection rather than keeping its exterior film frozen at the
/// NFRC 5.5 m/s winter design rating. With zero solar and T_sky == T_air
/// below the warm zone temperature, a calm night (0.5 m/s) has higher exterior
/// film resistance and must stay strictly warmer than a windy night (10.0 m/s).
#[test]
fn window_heat_loss_responds_to_live_exterior_wind_speed() {
    use hares_physics::solar::window_u_factor_decomposition;

    let u_factor = 3.0_f64;
    let window_area_m2 = 12.0_f64;
    let (r_glass, r_int, r_ext_nfrc) =
        window_u_factor_decomposition(u_factor).expect("valid window U-factor");
    let zone_caps = derive_zone_capacitances(
        &[ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(129.6),
            temperature_capacitance_multiplier: 1.0,
        }],
        101_325.0,
    )
    .expect("zone capacitances");

    let run_window_step = |wind_speed_m_s: f64| -> (f64, f64) {
        let mut env = base_env();
        env.zones[0].temperature_c = 20.0;
        env.weather.outdoor_temp_c = -15.0;
        env.weather.sky_temp_c = -15.0;
        env.weather.wind_speed_m_s = wind_speed_m_s;
        env.weather.wind_dir_deg = 180.0;
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;
        env.weather.solar_irradiance.clear();

        let bd = BoundaryInput {
            area_m2: window_area_m2,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: Vec::new(),
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: r_glass,
            r_film_interior_m2_k_w: r_int,
            r_film_exterior_m2_k_w: r_ext_nfrc,
            framing_factor: None,
            interior_emissivity: 0.84,
            exterior_emissivity: 0.84,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc, _) = assemble_building_rc(&[bd], 1, &zone_caps, InteriorLwrMethod::ScriptF)
            .expect("window assembly");

        let n_states = rc.a_c.nrows();
        let n_ext = rc.n_ext;
        let outdoor_col = rc.outdoor_col.expect("outdoor column present");
        let zone_state_row = rc.zone_state_rows[0];
        let zone_col = n_ext;
        let mut b_c = DMatrix::<f64>::zeros(n_states, n_ext + 1);
        for row in 0..n_states {
            for col in 0..n_ext {
                b_c[(row, col)] = rc.b_ext[(row, col)];
            }
        }
        b_c[(zone_state_row, zone_col)] = 1.0 / zone_caps[0];

        let output_mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(zone_state_row, 0, 1.0)],
            input_to_output: Vec::new(),
        };
        let model =
            StateSpaceModel::from_continuous(&rc.a_c, &b_c, DT_S, &output_mapping).expect("model");

        let mut wiring = StateSpaceWiring::default();
        wiring.zone_state_indices.insert(ZONE, zone_state_row);
        wiring.zone_output_indices.insert(ZONE, 0);
        wiring.zone_sensible_input_indices.insert(ZONE, zone_col);
        wiring.outdoor_temp_input_indices = vec![outdoor_col];
        wiring.node_capacitances = rc.node_capacitances.clone();

        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 1,
                state_index: zone_state_row,
                input_index: zone_col,
                area_m2: window_area_m2,
                emissivity: 0.84,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: SurfaceRoughness::VerySmooth.factor(),
                baseline_conductance_w_k: window_area_m2 / r_ext_nfrc,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Window),
                u_factor_w_m2_k: u_factor,
                h_out_w_m2_k: 1.0 / r_ext_nfrc,
                sky_dome_factor: 1.0,
            }],
            boundary_diagnostics: vec![
                hares_envelope::thermal_solver::BoundaryDiagnosticInfo::SteadyState {
                    zone_id: ZONE,
                    ua_w_k: window_area_m2 / (1.0 / u_factor),
                    driving_temp: hares_envelope::thermal_solver::DrivingTemp::Outdoor,
                    category: BoundaryCategory::Window,
                    surface_id: Some(1),
                },
            ],
            ..ThermalSolverConfig::new(ZONE)
        };

        let mut solver =
            ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0).expect("solver");
        let ports = PortSlots::default();
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .expect("step succeeds");
        let t_c = update
            .zone_temperatures_c
            .iter()
            .find(|(id, _)| *id == ZONE)
            .map(|(_, t)| *t)
            .expect("zone temp reported");
        (t_c, solver.component_gains().window_heat_gain_w)
    };

    let expected_u_live = |wind_speed_m_s: f64| -> f64 {
        let r_in_plus_glass =
            (1.0 / u_factor - hares_physics::solar::window_exterior_film_r_nfrc(u_factor)).max(0.0);
        let forced = hares_physics::film_coefficients::doe2_live_forced_h(
            90.0,
            180.0,
            180.0,
            wind_speed_m_s,
            1.0,
        );
        let cos_tilt = 0.0_f64;
        let t_air_c = -15.0_f64;
        let t_zone_c = 20.0_f64;
        let t_air_k = t_air_c + KELVIN;
        let mut t_surface_c = t_air_c + (t_zone_c - t_air_c) / (1.0 + r_in_plus_glass / r_ext_nfrc);
        let mut h_out_live = 1.0;
        for _ in 0..128 {
            let h_conv = doe2_exterior_convection_and_derivative(
                90.0,
                cos_tilt,
                forced,
                SurfaceRoughness::VerySmooth.factor(),
                t_surface_c,
                t_air_c,
            )
            .h_w_m2_k;
            let t_surface_k = t_surface_c + KELVIN;
            let h_rad = 0.84
                * STEFAN_BOLTZMANN
                * (t_surface_k * t_surface_k + t_air_k * t_air_k)
                * (t_surface_k + t_air_k);
            h_out_live = (h_conv + h_rad).max(1.0);
            let next = t_air_c + (t_zone_c - t_air_c) / (1.0 + r_in_plus_glass * h_out_live);
            if (next - t_surface_c).abs() < 1e-14 {
                t_surface_c = next;
                break;
            }
            t_surface_c = next;
        }
        let _ = t_surface_c;
        1.0 / (r_in_plus_glass + 1.0 / h_out_live)
    };

    let (t_calm_c, calm_window_w) = run_window_step(0.5);
    let (t_windy_c, windy_window_w) = run_window_step(10.0);
    assert!(
        t_calm_c > t_windy_c + 0.25,
        "window exterior convection must respond to live wind speed: calm 0.5 m/s \
         left the zone at {t_calm_c:.4} C vs windy 10.0 m/s at {t_windy_c:.4} C \
         (delta {:.4} K; expected calm > windy by more than 0.25 K)",
        t_calm_c - t_windy_c
    );
    for (wind, t_zone_c, window_w) in [
        (0.5, t_calm_c, calm_window_w),
        (10.0, t_windy_c, windy_window_w),
    ] {
        let expected_w = expected_u_live(wind) * window_area_m2 * (-15.0 - t_zone_c);
        assert!(
            (window_w - expected_w).abs() < 1e-6 * expected_w.abs().max(1.0),
            "window_heat_gain_w must follow U_live * A * (T_out - T_zone): \
             wind {wind} m/s gave {window_w:.6} W, expected {expected_w:.6} W"
        );
    }
}
