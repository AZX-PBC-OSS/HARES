//! Behavioural integration tests for two-way 2D Kiva ground coupling in the
//! real `ThermalSolver`: energy closure, commit-only soil updates, failed-step
//! atomicity, checkpoint continuity, fail-closed snapshot validation,
//! initialization modes, and both outer-node and direct-zone HARES interface
//! paths.

use std::collections::HashMap;

use chrono::Duration as ChronoDuration;
use hares_envelope::boundary_rc::{
    BoundaryInput, ExteriorTarget, InteriorLwrMethod, LayerInput,
    TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT, ZoneInput, assemble_building_rc,
    derive_zone_capacitances,
};
use hares_envelope::{
    BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, ExteriorSurfaceInfo,
    GroundDomainInitialization, GroundDomainSnapshot, GroundDriver, GroundInterface,
    GroundInterfaceReconstruction, InfiltrationMethod, InteriorConvectionSurface,
    InteriorLwrZoneConfig, InteriorSurfaceInfo, KivaGroundDomainConfig, OutputMapping,
    StateSpaceModel, StateSpaceWiring, THERMAL_SNAPSHOT_SCHEMA_VERSION, ThermalInputPhase,
    ThermalSnapshot, ThermalSolver, ThermalSolverConfig, ThermalSolverError,
};
use hares_physics::kiva_2d::{
    DailyWeather, FoundationFace, GroundDomain2DConfig, HarmonicWeather, InitializationMode,
};
use hares_types::{
    DomainUpdate, EnvironmentState, HaresError, PortSlots, SurfaceIrradiance, ThermalAccumulator,
    ZoneId,
};
use nalgebra::{DMatrix, DVector};

mod common;

#[cfg(feature = "profiling")]
use hares_envelope::KivaGroundCounters;

const DT_S: f64 = 60.0;
const ZONE: ZoneId = ZoneId(1);
const AREA_M2: f64 = 48.0;
const PERIMETER_M: f64 = 28.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterfacePath {
    OuterNode,
    DirectZone,
    DirectZoneScriptF,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InitializationKind {
    ApproximateHarmonic,
    AnnualWeatherHistory,
    NonAnnualWeatherHistory,
}

struct FixtureInfo {
    node_terms: Vec<(usize, f64)>,
    model: StateSpaceModel,
}

fn harmonic_constant(temp_c: f64) -> HarmonicWeather {
    HarmonicWeather {
        mean_ground_temp_c: temp_c,
        amplitude_c: 0.0,
        phase_day: 35.0,
        day_of_year: 1.0,
    }
}

fn domain_config(below_grade_depth_m: f64) -> GroundDomain2DConfig {
    GroundDomain2DConfig::new(AREA_M2, PERIMETER_M, below_grade_depth_m, 1.5, 0.05, 10.0)
}

fn annual_constant_days(temp_c: f64) -> Vec<DailyWeather> {
    (0..365)
        .map(|_| DailyWeather {
            outdoor_air_temp_c: temp_c,
            sky_temp_c: temp_c,
            local_wind_speed_m_s: 0.0,
        })
        .collect()
}

fn kiva_setup(
    domain: GroundDomain2DConfig,
    initialization: GroundDomainInitialization,
    local_wind_factor: f64,
) -> KivaGroundDomainConfig {
    KivaGroundDomainConfig {
        domain,
        initialization,
        floor_surface_resistance_m2_k_w: 0.17,
        wall_surface_resistance_m2_k_w: 0.17,
        local_wind_factor,
    }
}

fn make_env(outdoor_c: f64, zone_c: f64, wind_speed_m_s: f64) -> EnvironmentState {
    let mut env = common::floor_buoyancy_env(zone_c, 10.0);
    env.time_res = ChronoDuration::seconds(DT_S as i64);
    env.zones[0].volume_m3 = 129.6;
    env.weather.outdoor_temp_c = outdoor_c;
    env.weather.sky_temp_c = 10.0;
    env.weather.wind_speed_m_s = wind_speed_m_s;
    env.weather.ghi_w_m2 = 0.0;
    env.weather.ground_t_mean_c = 10.0;
    env.weather.ground_t_amplitude_c = 0.0;
    env.weather.ground_phase_day = 35.0;
    env.weather.day_of_year = 1.0;
    env
}

fn build_solver(
    interface_path: InterfacePath,
    with_infiltration: bool,
    initialization: InitializationKind,
    extra_domain: Option<(GroundDomain2DConfig, f64)>,
) -> Result<(ThermalSolver, EnvironmentState, FixtureInfo), ThermalSolverError> {
    build_solver_with_face(
        interface_path,
        with_infiltration,
        initialization,
        FoundationFace::Floor,
        0.0,
        extra_domain,
    )
}

fn build_solver_with_face(
    interface_path: InterfacePath,
    with_infiltration: bool,
    initialization: InitializationKind,
    face: FoundationFace,
    below_grade_depth_m: f64,
    extra_domain: Option<(GroundDomain2DConfig, f64)>,
) -> Result<(ThermalSolver, EnvironmentState, FixtureInfo), ThermalSolverError> {
    build_solver_with_face_and_tarp(
        interface_path,
        with_infiltration,
        initialization,
        face,
        below_grade_depth_m,
        extra_domain,
        1.0,
    )
}

fn build_solver_with_face_and_tarp(
    interface_path: InterfacePath,
    with_infiltration: bool,
    initialization: InitializationKind,
    face: FoundationFace,
    below_grade_depth_m: f64,
    extra_domain: Option<(GroundDomain2DConfig, f64)>,
    first_domain_wind_factor: f64,
) -> Result<(ThermalSolver, EnvironmentState, FixtureInfo), ThermalSolverError> {
    let zone_inputs = vec![ZoneInput {
        floor_area_m2: Some(AREA_M2),
        volume_m3: Some(129.6),
        temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
    }];
    let zone_caps = derive_zone_capacitances(
        &zone_inputs,
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .expect("zone capacitance");
    let driver = GroundDriver::kiva_interface(0, face);
    let boundary_area_m2 = if face == FoundationFace::Wall {
        PERIMETER_M * below_grade_depth_m
    } else {
        AREA_M2
    };
    let material_layers = if interface_path == InterfacePath::OuterNode {
        vec![LayerInput {
            thickness_m: 0.2,
            conductivity_w_m_k: 1.5,
            density_kg_m3: 2300.0,
            specific_heat_j_kg_k: 880.0,
            area_m2: boundary_area_m2,
        }]
    } else {
        Vec::new()
    };
    let fallback_r = if interface_path == InterfacePath::OuterNode {
        0.0
    } else {
        2.5
    };
    let boundary = BoundaryInput {
        area_m2: boundary_area_m2,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Ground,
        material_layers,
        precomputed_rc: Vec::new(),
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: fallback_r,
        r_film_interior_m2_k_w: 0.12,
        r_film_exterior_m2_k_w: 0.0,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        ground_driver: driver,
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    };
    let interior_lwr_method = if interface_path == InterfacePath::DirectZoneScriptF {
        InteriorLwrMethod::ScriptF
    } else {
        InteriorLwrMethod::StarMesh
    };
    let (rc, diagnostics) =
        assemble_building_rc(&[boundary], 1, &zone_caps, interior_lwr_method).expect("RC assembly");
    let n_states = rc.a_c.nrows();
    let n_ext = rc.n_ext;
    let zone_state_row = rc.zone_state_rows[0];
    let zone_col = n_ext;
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_ext + 1);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }
    b_c[(zone_state_row, zone_col)] = 1.0 / zone_caps[0];
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(zone_state_row, 0, 1.0)],
        input_to_output: Vec::new(),
    };
    let model =
        StateSpaceModel::from_continuous(&rc.a_c, &b_c, DT_S, &mapping).expect("state-space model");
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, zone_state_row)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, zone_col)]),
        outdoor_temp_input_indices: Vec::new(),
        ground_temp_input_indices: rc.ground_cols.iter().map(|(_, col)| *col).collect(),
        ground_drivers: rc.ground_cols.iter().map(|(driver, _)| *driver).collect(),
        indoor_temp_input_indices: Vec::new(),
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::from([(ZONE, zone_caps[0])]),
        node_capacitances: rc.node_capacitances.clone(),
        node_index: rc.node_index.clone(),
    };
    let diag = &diagnostics.boundaries[0];
    let (state_index, conductance_w_k) = match interface_path {
        InterfacePath::OuterNode => {
            let info = rc.layer_info.get(&0).expect("outer node info");
            let outer_row = rc.node_index[&info.outer_node];
            let r_ext = diag.r_film_ext_m2_k_w + diag.r_outer_half_m2_k_w.unwrap();
            (outer_row, boundary_area_m2 / r_ext)
        }
        InterfacePath::DirectZone => (
            zone_state_row,
            boundary_area_m2 / (fallback_r + diag.r_film_ext_m2_k_w),
        ),
        InterfacePath::DirectZoneScriptF => (zone_state_row, diag.ua_w_per_k),
    };
    let reconstruction = if interface_path == InterfacePath::DirectZone {
        let map = rc
            .surface_schur_maps
            .get(&0)
            .expect("the massless StarMesh boundary has a floating-surface map");
        Some(GroundInterfaceReconstruction {
            temp_from_state: map.state_weights.clone(),
            temp_from_ext: map.ext_weights.clone(),
            cross_sources: Vec::new(),
        })
    } else {
        None
    };
    let initialization = match initialization {
        InitializationKind::ApproximateHarmonic => {
            GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0))
        }
        InitializationKind::AnnualWeatherHistory => GroundDomainInitialization::WeatherHistory {
            days: annual_constant_days(10.0),
            start_day_of_year: 1.0,
        },
        InitializationKind::NonAnnualWeatherHistory => GroundDomainInitialization::WeatherHistory {
            days: vec![
                DailyWeather {
                    outdoor_air_temp_c: 10.0,
                    sky_temp_c: 10.0,
                    local_wind_speed_m_s: 0.0,
                };
                30
            ],
            start_day_of_year: 1.0,
        },
    };
    let mut ground_domains = vec![kiva_setup(
        domain_config(below_grade_depth_m),
        initialization,
        first_domain_wind_factor,
    )];
    if let Some((domain, local_wind_factor)) = extra_domain {
        ground_domains.push(kiva_setup(
            domain,
            GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
            local_wind_factor,
        ));
    }
    let mut config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: if with_infiltration {
            vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })]
        } else {
            Vec::new()
        },
        interior_lwr_method,
        boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
            zone_id: ZONE,
            ua_w_k: diag.ua_w_per_k,
            driving_temp: DrivingTemp::Ground(driver),
            category: match face {
                FoundationFace::Floor => BoundaryCategory::Floor,
                FoundationFace::Wall => BoundaryCategory::Wall,
            },
            surface_id: None,
        }],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index,
            conductance_w_k,
            reconstruction,
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    config.ground_domains = ground_domains;
    let env = make_env(15.0, 20.0, 1.0);
    let fixture_model = model.clone();
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0)?;
    let mut node_terms: Vec<(usize, f64)> = rc
        .node_index
        .iter()
        .map(|(node, &row)| (row, rc.node_capacitances[node]))
        .collect();
    node_terms.sort_unstable_by_key(|&(row, _)| row);
    Ok((
        solver,
        env,
        FixtureInfo {
            node_terms,
            model: fixture_model,
        },
    ))
}

fn hares_energy_j(solver: &ThermalSolver, info: &FixtureInfo) -> f64 {
    let state = solver.state_vector();
    info.node_terms.iter().map(|&(row, c)| c * state[row]).sum()
}

fn ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    }
}

fn assert_close(actual: f64, expected: f64, tolerance: f64, context: &str) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{context}: actual={actual:e}, expected={expected:e}, diff={:e}, tolerance={tolerance:e}",
        actual - expected
    );
}

fn assert_ground_snapshots_bitwise_eq(a: &[GroundDomainSnapshot], b: &[GroundDomainSnapshot]) {
    assert_eq!(a.len(), b.len(), "ground domain count");
    for (domain, (sa, sb)) in a.iter().zip(b).enumerate() {
        assert_eq!(sa.domain_index, sb.domain_index, "domain {domain} identity");
        assert_eq!(sa.faces, sb.faces, "domain {domain} face map");
        let sa = &sa.state;
        let sb = &sb.state;
        assert_eq!(sa.cell_temperatures_c.len(), sb.cell_temperatures_c.len());
        for (i, (va, vb)) in sa
            .cell_temperatures_c
            .iter()
            .zip(&sb.cell_temperatures_c)
            .enumerate()
        {
            assert_eq!(va.to_bits(), vb.to_bits(), "domain {domain} cell {i}");
        }
        assert_eq!(
            sa.pending_interface_temperatures_c.len(),
            sb.pending_interface_temperatures_c.len()
        );
        for (i, (va, vb)) in sa
            .pending_interface_temperatures_c
            .iter()
            .zip(&sb.pending_interface_temperatures_c)
            .enumerate()
        {
            assert_eq!(va.to_bits(), vb.to_bits(), "domain {domain} pending {i}");
        }
    }
}

fn assert_snapshot_bitwise_eq(a: &ThermalSnapshot, b: &ThermalSnapshot) {
    assert_eq!(a.x.len(), b.x.len());
    for (i, (va, vb)) in a.x.iter().zip(&b.x).enumerate() {
        assert_eq!(va.to_bits(), vb.to_bits(), "x[{i}]");
    }
    for (i, (va, vb)) in a.last_u.iter().zip(&b.last_u).enumerate() {
        assert_eq!(va.to_bits(), vb.to_bits(), "last_u[{i}]");
    }
    assert_ground_snapshots_bitwise_eq(&a.ground_domains, &b.ground_domains);
    assert_eq!(a.input_phase, b.input_phase);
    assert_eq!(a, b, "the full thermal snapshots must match");
}

fn assert_multi_step_interface_energy_balance(
    path: InterfacePath,
    face: FoundationFace,
    depth_m: f64,
    with_infiltration: bool,
) {
    let (mut solver, env, info) = build_solver_with_face(
        path,
        with_infiltration,
        InitializationKind::ApproximateHarmonic,
        face,
        depth_m,
        None,
    )
    .unwrap();
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    for step in 0..12 {
        let before_x = solver.state_vector().to_vec();
        let before_hares = hares_energy_j(&solver, &info);
        let before_soil = solver.ground_domain(0).expect("domain").stored_energy_j();
        solver.prepare_inputs(&p, &env).expect("prepare");
        assert_eq!(
            solver.snapshot_state().input_phase,
            ThermalInputPhase::Prepared
        );
        solver
            .integrate(&p, &env, &mut out)
            .unwrap_or_else(|err| panic!("{path:?} {face:?} step {step}: {err}"));
        let integrated = solver.snapshot_state();
        assert_eq!(integrated.input_phase, ThermalInputPhase::Integrated);
        let after_hares = hares_energy_j(&solver, &info);
        let domain = solver.ground_domain(0).expect("domain");
        let applied_interface_j = domain.face_heat_flow_w(face).unwrap() * DT_S;
        let soil_delta_j = domain.stored_energy_j() - before_soil;
        let outcome = solver.last_ground_domain_outcome(0).unwrap();
        if step == 0 {
            assert!(
                applied_interface_j.abs() > 1.0,
                "{path:?}: interface flux must be non-zero for a meaningful balance test"
            );
        }
        assert_close(
            soil_delta_j,
            outcome.net_boundary_energy_j,
            1e-9 * soil_delta_j.abs().max(1.0),
            "domain stored energy closes against its own boundary outcome",
        );
        let raw_next = info.model.step(
            &DVector::from_column_slice(&before_x),
            &DVector::from_column_slice(&integrated.last_u),
        );
        let raw_after_hares = info
            .node_terms
            .iter()
            .map(|&(row, capacitance)| capacitance * raw_next[row])
            .sum::<f64>();
        if step == 0 && with_infiltration {
            assert!(
                (after_hares - raw_after_hares).abs() > 1.0,
                "the committed state must include a non-zero Woodbury response"
            );
        }
        let scale =
            (raw_after_hares.abs() + before_hares.abs() + applied_interface_j.abs()).max(1.0);
        assert_close(
            (raw_after_hares - before_hares) + applied_interface_j,
            0.0,
            1e-8 * scale,
            "raw RC-network + soil interface energy balance",
        );
    }
}

#[test]
fn kiva_interface_energy_balance_closes_across_multi_step_runs() {
    for path in [
        InterfacePath::OuterNode,
        InterfacePath::DirectZone,
        InterfacePath::DirectZoneScriptF,
    ] {
        for with_infiltration in [false, true] {
            assert_multi_step_interface_energy_balance(
                path,
                FoundationFace::Floor,
                0.0,
                with_infiltration,
            );
        }
    }
}

#[test]
fn kiva_wall_interface_remains_stable_and_closes_energy_across_multi_step_runs() {
    assert_multi_step_interface_energy_balance(
        InterfacePath::OuterNode,
        FoundationFace::Wall,
        2.0,
        false,
    );
}

#[test]
fn prepare_and_ideal_capacity_solves_leave_kiva_state_unchanged_until_integrate() {
    let (mut solver, env, _) = build_solver(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    let p = ports();
    solver.prepare_inputs(&p, &env).expect("prepare");
    let prepared = solver.snapshot_state();
    assert_eq!(prepared.input_phase, ThermalInputPhase::Prepared);
    assert!(
        !prepared.last_coupling.is_empty(),
        "the infiltration fixture must exercise the Woodbury ZOH coupling path"
    );
    for target in [19.0, 21.0, 22.5] {
        solver.solve_ideal_capacity_for_target(ZONE, target);
    }
    let after_solves = solver.snapshot_state();
    assert_ground_snapshots_bitwise_eq(&after_solves.ground_domains, &prepared.ground_domains);
    assert_eq!(after_solves.input_phase, ThermalInputPhase::Prepared);
    solver.prepare_inputs(&p, &env).expect("re-prepare");
    let after_reprepare = solver.snapshot_state();
    assert_ground_snapshots_bitwise_eq(&after_reprepare.ground_domains, &prepared.ground_domains);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    solver.integrate(&p, &env, &mut out).expect("integrate");
    let integrated = solver.snapshot_state();
    assert_eq!(integrated.input_phase, ThermalInputPhase::Integrated);
    assert!(
        integrated.ground_domains[0].state.cell_temperatures_c
            != prepared.ground_domains[0].state.cell_temperatures_c
            || integrated.ground_domains[0]
                .state
                .pending_interface_temperatures_c
                != prepared.ground_domains[0]
                    .state
                    .pending_interface_temperatures_c,
        "the committed integrate must advance the Kiva soil state"
    );
}

#[test]
fn failed_multi_domain_preparation_leaves_kiva_state_atomic_and_retry_matches_clean_step() {
    // Domain 1's grade wind factor makes the windy forcing overflow to a
    // non-finite local wind, failing its preparation after domain 0 has been
    // prepared. No domain commits, and the calm retry must match a clean
    // uninterrupted step.
    let extra = Some((
        GroundDomain2DConfig::new(20.0, 18.0, 2.0, 1.5, 0.05, 10.0),
        1.0e308,
    ));
    let (mut failing, mut env_calm, _) = build_solver(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        extra,
    )
    .unwrap();
    env_calm.weather.wind_speed_m_s = 0.0;
    let (mut reference, _, _) = build_solver(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        extra,
    )
    .unwrap();
    let p = ports();
    let bad_env = make_env(15.0, 20.0, 10.0);
    failing.prepare_inputs(&p, &bad_env).expect("bad prepare");
    let before_integrate = failing.snapshot_state();
    let before_face_flux_w = failing
        .ground_domain(0)
        .expect("coupled domain")
        .face_heat_flow_w(FoundationFace::Floor)
        .expect("floor flux");
    let before_outcomes: Vec<u64> = (0..2)
        .map(|idx| {
            failing
                .last_ground_domain_outcome(idx)
                .expect("domain outcome")
                .net_boundary_energy_j
                .to_bits()
        })
        .collect();
    let footprints_before: Vec<usize> = (0..2)
        .map(|idx| {
            failing
                .ground_domain(idx)
                .expect("coupled domain")
                .memory_footprint_bytes()
        })
        .collect();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let err = failing
        .integrate(&p, &bad_env, &mut out)
        .expect_err("the windy forcing must fail the second domain during preparation");
    assert!(
        err.to_string().contains("ground domain 1"),
        "the failure must name the failing domain: {err}"
    );
    let after_failed = failing.snapshot_state();
    assert_snapshot_bitwise_eq(&after_failed, &before_integrate);
    #[cfg(feature = "profiling")]
    {
        let counters = failing.kiva_ground_counters();
        assert_eq!(
            counters.domain_advances, 0,
            "a failed multi-domain step commits zero domain advances"
        );
    }
    for (idx, &before) in footprints_before.iter().enumerate() {
        assert_eq!(
            failing
                .ground_domain(idx)
                .expect("coupled domain")
                .memory_footprint_bytes(),
            before,
            "a failed multi-domain preparation must return domain {idx}'s grade-scratch buffers"
        );
    }
    assert_eq!(
        failing
            .ground_domain(0)
            .expect("coupled domain")
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor flux")
            .to_bits(),
        before_face_flux_w.to_bits(),
        "a failed step must not publish the attempted interface flux"
    );
    for (idx, &before) in before_outcomes.iter().enumerate() {
        assert_eq!(
            failing
                .last_ground_domain_outcome(idx)
                .expect("domain outcome")
                .net_boundary_energy_j
                .to_bits(),
            before,
            "a failed multi-domain step must leave domain {idx} last outcome unchanged"
        );
    }

    failing.prepare_inputs(&p, &env_calm).expect("calm prepare");
    reference
        .prepare_inputs(&p, &env_calm)
        .expect("ref prepare");
    failing
        .integrate(&p, &env_calm, &mut out)
        .expect("calm retry");
    reference
        .integrate(&p, &env_calm, &mut out)
        .expect("reference integrate");
    assert_snapshot_bitwise_eq(&failing.snapshot_state(), &reference.snapshot_state());
    for idx in 0..2 {
        assert_eq!(
            failing
                .last_ground_domain_outcome(idx)
                .expect("domain outcome")
                .net_boundary_energy_j
                .to_bits(),
            reference
                .last_ground_domain_outcome(idx)
                .expect("domain outcome")
                .net_boundary_energy_j
                .to_bits(),
            "retry domain {idx} outcome must match the reference bitwise"
        );
    }
    #[cfg(feature = "profiling")]
    {
        let counters = failing.kiva_ground_counters();
        assert_eq!(
            counters.domain_advances, 2,
            "only the calm retry commits the two domain advances"
        );
    }
}

#[test]
fn single_domain_non_finite_forcing_fails_preparation_and_retry_matches_clean_step() {
    // A huge grade wind factor overflows the local wind forcing to a
    // non-finite value, failing the single domain's preparation before any
    // committed state is published. The failed step must leave checkpointed
    // soil state, pending interface temperatures, face boundaries, and the
    // last outcome bitwise unchanged, and the calm retry must match an
    // uninterrupted step.
    let build = || {
        build_solver_with_face_and_tarp(
            InterfacePath::OuterNode,
            true,
            InitializationKind::ApproximateHarmonic,
            FoundationFace::Wall,
            2.0,
            None,
            1.0e308,
        )
        .unwrap()
    };
    let (mut failing, mut env_calm, _) = build();
    env_calm.weather.wind_speed_m_s = 0.0;
    let (mut reference, _, _) = build_solver_with_face_and_tarp(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        FoundationFace::Wall,
        2.0,
        None,
        1.0,
    )
    .unwrap();
    let p = ports();
    let bad_env = make_env(15.0, 20.0, 10.0);
    failing.prepare_inputs(&p, &bad_env).expect("bad prepare");
    let before_integrate = failing.snapshot_state();
    let before_floor_flux = failing
        .ground_domain(0)
        .expect("coupled domain")
        .face_heat_flow_w(FoundationFace::Floor)
        .expect("floor flux");
    let before_wall_flux = failing
        .ground_domain(0)
        .expect("coupled domain")
        .face_heat_flow_w(FoundationFace::Wall)
        .expect("wall flux");
    let before_outcome = failing
        .last_ground_domain_outcome(0)
        .expect("domain outcome");
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let err = failing
        .integrate(&p, &bad_env, &mut out)
        .expect_err("the overflowing local wind must fail the single domain preparation");
    assert!(
        err.to_string().contains("ground domain 0"),
        "the failure must name the failing domain: {err}"
    );
    assert_snapshot_bitwise_eq(&failing.snapshot_state(), &before_integrate);
    assert_eq!(
        failing
            .ground_domain(0)
            .expect("coupled domain")
            .face_heat_flow_w(FoundationFace::Floor)
            .expect("floor flux")
            .to_bits(),
        before_floor_flux.to_bits(),
        "a failed single-domain step must leave the floor boundary unchanged"
    );
    assert_eq!(
        failing
            .ground_domain(0)
            .expect("coupled domain")
            .face_heat_flow_w(FoundationFace::Wall)
            .expect("wall flux")
            .to_bits(),
        before_wall_flux.to_bits(),
        "a failed single-domain step must leave the wall boundary unchanged"
    );
    assert_eq!(
        failing
            .last_ground_domain_outcome(0)
            .expect("domain outcome")
            .net_boundary_energy_j
            .to_bits(),
        before_outcome.net_boundary_energy_j.to_bits(),
        "a failed single-domain step must not publish the attempted outcome"
    );
    #[cfg(feature = "profiling")]
    {
        let counters = failing.kiva_ground_counters();
        assert_eq!(
            counters.domain_advances, 0,
            "a failed single-domain step commits zero domain advances"
        );
    }

    failing
        .prepare_inputs(&p, &env_calm)
        .expect("calm failing prepare");
    reference
        .prepare_inputs(&p, &env_calm)
        .expect("calm reference prepare");
    failing
        .integrate(&p, &env_calm, &mut out)
        .expect("calm retry");
    reference
        .integrate(&p, &env_calm, &mut out)
        .expect("reference integrate");
    assert_snapshot_bitwise_eq(&failing.snapshot_state(), &reference.snapshot_state());
    assert_eq!(
        failing
            .last_ground_domain_outcome(0)
            .expect("domain outcome")
            .net_boundary_energy_j
            .to_bits(),
        reference
            .last_ground_domain_outcome(0)
            .expect("domain outcome")
            .net_boundary_energy_j
            .to_bits(),
        "retry outcome must match the reference bitwise"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        failing.kiva_ground_counters().domain_advances,
        1,
        "only the calm retry commits the single domain advance"
    );
}

#[test]
fn snapshot_restore_preserves_bitwise_trajectory_on_prepared_and_integrated_boundaries() {
    let (mut continuous, env, _) = build_solver(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    let p = ports();
    let mut prepared_restore: Option<ThermalSolver> = None;
    let mut integrated_restore: Option<ThermalSolver> = None;
    for step in 0..3 {
        continuous
            .prepare_inputs(&p, &env)
            .expect("continuous prepare");
        if let Some(restored) = prepared_restore.as_mut() {
            restored
                .prepare_inputs(&p, &env)
                .expect("prepared-step prepare");
        }
        if let Some(restored) = integrated_restore.as_mut() {
            restored
                .prepare_inputs(&p, &env)
                .expect("integrated-step prepare");
        }
        if step == 0 {
            let snap: ThermalSnapshot = serde_json::from_value(
                serde_json::to_value(continuous.snapshot_state())
                    .expect("serialize Prepared Kiva snapshot"),
            )
            .expect("deserialize Prepared Kiva snapshot");
            assert_eq!(snap.input_phase, ThermalInputPhase::Prepared);
            assert_eq!(snap.ground_domains.len(), 1);
            let (mut restored, _, _) = build_solver(
                InterfacePath::OuterNode,
                true,
                InitializationKind::ApproximateHarmonic,
                None,
            )
            .unwrap();
            restored
                .restore_state(&snap)
                .expect("restore Prepared snapshot");
            assert_snapshot_bitwise_eq(&restored.snapshot_state(), &snap);
            prepared_restore = Some(restored);
        }
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        continuous
            .integrate(&p, &env, &mut out)
            .expect("continuous integrate");
        if let Some(restored) = prepared_restore.as_mut() {
            let mut out_restored = DomainUpdate::empty(hares_types::THERMAL);
            restored
                .integrate(&p, &env, &mut out_restored)
                .expect("prepared-boundary restored integrate");
            assert_snapshot_bitwise_eq(&restored.snapshot_state(), &continuous.snapshot_state());
        }
        if step == 0 {
            let snap: ThermalSnapshot = serde_json::from_value(
                serde_json::to_value(continuous.snapshot_state())
                    .expect("serialize Integrated Kiva snapshot"),
            )
            .expect("deserialize Integrated Kiva snapshot");
            assert_eq!(snap.input_phase, ThermalInputPhase::Integrated);
            assert_eq!(snap.ground_domains.len(), 1);
            let (mut restored, _, _) = build_solver(
                InterfacePath::OuterNode,
                true,
                InitializationKind::ApproximateHarmonic,
                None,
            )
            .unwrap();
            restored
                .restore_state(&snap)
                .expect("restore Integrated snapshot");
            assert_snapshot_bitwise_eq(&restored.snapshot_state(), &snap);
            integrated_restore = Some(restored);
        } else if let Some(restored) = integrated_restore.as_mut() {
            let mut out_restored = DomainUpdate::empty(hares_types::THERMAL);
            restored
                .integrate(&p, &env, &mut out_restored)
                .expect("integrated-boundary restored integrate");
            assert_snapshot_bitwise_eq(&restored.snapshot_state(), &continuous.snapshot_state());
        }
    }
}

#[test]
fn corrupted_snapshots_fail_closed_without_mutating_live_solver_state() {
    let (mut solver, _, _) = build_solver(
        InterfacePath::OuterNode,
        true,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    let valid = solver.snapshot_state();
    assert_eq!(valid.ground_domains.len(), 1);
    let live_before = solver.snapshot_state();

    let mut bad = valid.clone();
    bad.schema_version = 9;
    let err = solver.restore_state(&bad).unwrap_err();
    assert!(err.to_string().contains("schema version: got 9"), "{err}");
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

    let mut bad = valid.clone();
    bad.ground_domains.clear();
    let err = solver.restore_state(&bad).unwrap_err();
    assert!(err.to_string().contains("ground_domains"), "{err}");
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

    let mut bad = valid.clone();
    bad.ground_domains[0].state.cell_temperatures_c.pop();
    let err = solver.restore_state(&bad).unwrap_err();
    assert!(err.to_string().contains("cell temperature count"), "{err}");
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

    for bad_value in [f64::NAN, f64::INFINITY] {
        let mut bad = valid.clone();
        bad.ground_domains[0].state.cell_temperatures_c[0] = bad_value;
        assert!(solver.restore_state(&bad).is_err());
        assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

        let mut bad = valid.clone();
        bad.ground_domains[0].state.pending_interface_temperatures_c[0] = bad_value;
        assert!(solver.restore_state(&bad).is_err());
        assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);
    }

    let mut bad = valid.clone();
    bad.ground_domains[0]
        .state
        .pending_interface_temperatures_c
        .clear();
    let err = solver.restore_state(&bad).unwrap_err();
    assert!(err.to_string().contains("pending interface"), "{err}");
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

    // Unknown/foreign schema versions, wrong face map, and reordered
    // entries on a two-domain solver all fail before any mutation.
    let mut bad = valid.clone();
    bad.schema_version = THERMAL_SNAPSHOT_SCHEMA_VERSION - 1;
    assert!(solver.restore_state(&bad).is_err());
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);

    let extra = Some((
        GroundDomain2DConfig::new(20.0, 18.0, 2.0, 1.5, 0.05, 10.0),
        1.0,
    ));
    let (mut two_domain, _, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::ApproximateHarmonic,
        extra,
    )
    .unwrap();
    let valid_two = two_domain.snapshot_state();
    assert_eq!(valid_two.ground_domains.len(), 2);
    assert_ne!(
        valid_two.ground_domains[0]
            .state
            .pending_interface_temperatures_c
            .len(),
        valid_two.ground_domains[1]
            .state
            .pending_interface_temperatures_c
            .len(),
        "the slab and basement domains must have distinct face maps"
    );
    let before_two = two_domain.snapshot_state();
    let mut wrong_faces = valid_two.clone();
    wrong_faces.ground_domains[1].faces.clear();
    let err = two_domain.restore_state(&wrong_faces).unwrap_err();
    assert!(err.to_string().contains("faces"), "{err}");
    assert_snapshot_bitwise_eq(&two_domain.snapshot_state(), &before_two);
    let mut swapped = valid_two.clone();
    swapped.ground_domains.swap(0, 1);
    assert!(two_domain.restore_state(&swapped).is_err());
    assert_snapshot_bitwise_eq(&two_domain.snapshot_state(), &before_two);
}

#[test]
fn corrupted_snapshots_reject_same_shape_domain_reordering() {
    let extra = Some((domain_config(0.0), 1.0));
    let (mut solver, env, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::ApproximateHarmonic,
        extra,
    )
    .unwrap();
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    solver.prepare_inputs(&p, &env).expect("prepare");
    solver.integrate(&p, &env, &mut out).expect("integrate");

    let valid = solver.snapshot_state();
    assert_eq!(valid.ground_domains.len(), 2);
    assert_eq!(
        valid.ground_domains[0].state.cell_temperatures_c.len(),
        valid.ground_domains[1].state.cell_temperatures_c.len()
    );
    assert_eq!(
        valid.ground_domains[0]
            .state
            .pending_interface_temperatures_c
            .len(),
        valid.ground_domains[1]
            .state
            .pending_interface_temperatures_c
            .len()
    );
    assert_ne!(
        valid.ground_domains[0].state, valid.ground_domains[1].state,
        "the coupled and uncoupled domains must hold different states for this check"
    );

    let mut swapped = valid.clone();
    swapped.ground_domains.swap(0, 1);
    let live_before = solver.snapshot_state();
    let err = solver
        .restore_state(&swapped)
        .expect_err("construction-order domain mapping must reject swapped same-shape states");
    let message = err.to_string();
    assert!(
        message.contains("ground_domains") && message.contains("domain_index"),
        "{message}"
    );
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);
}

#[test]
fn legacy_snapshot_payload_reports_version_mismatch() {
    let (mut solver, _, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    let live_before = solver.snapshot_state();
    let mut legacy = serde_json::to_value(&live_before).expect("serialize current snapshot");
    legacy["schema_version"] = serde_json::json!(9);
    let obj = legacy.as_object_mut().expect("snapshot JSON object");
    for field in [
        "ground_domains",
        "ventilation_balanced",
        "ventilation_direction",
        "zone_ventilation_flow_m3_s",
        "last_mixing",
    ] {
        obj.remove(field);
    }

    let snapshot: ThermalSnapshot = serde_json::from_value(legacy)
        .expect("a v9 payload must remain parseable so restore can report its version");
    let err = solver.restore_state(&snapshot).unwrap_err();

    assert!(
        err.to_string()
            .contains("schema version: got 9, expected 11"),
        "the old payload must produce an actionable version error: {err}"
    );
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &live_before);
}

#[test]
fn kiva_mapping_and_initialization_modes_are_validated_and_reported() {
    let (solver, _, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::AnnualWeatherHistory,
        None,
    )
    .unwrap();
    assert_eq!(
        solver.ground_domain_initialization_mode(0),
        Some(InitializationMode::WeatherHistory)
    );
    let (solver, _, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::NonAnnualWeatherHistory,
        None,
    )
    .unwrap();
    assert_eq!(
        solver.ground_domain_initialization_mode(0),
        Some(InitializationMode::ApproximateHarmonic)
    );
    let (solver, _, _) = build_solver(
        InterfacePath::OuterNode,
        false,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    assert_eq!(
        solver.ground_domain_initialization_mode(0),
        Some(InitializationMode::ApproximateHarmonic)
    );

    // A KivaInterface driver whose domain has no below-grade wall must be
    // rejected with the missing face named before any solver exists.
    let setup = kiva_setup(
        domain_config(0.0),
        GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
        1.0,
    );
    let driver = GroundDriver::kiva_interface(0, FoundationFace::Wall);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ground_domains: vec![setup],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index: 0,
            conductance_w_k: 10.0,
            reconstruction: None,
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let (c_a, c_b) = (10.0_f64, 200_000.0_f64);
    let model = StateSpaceModel::from_continuous(
        &DMatrix::from_row_slice(1, 1, &[-c_a / c_b]),
        &DMatrix::from_row_slice(1, 2, &[c_a / c_b, 1.0 / c_b]),
        DT_S,
        &OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: Vec::new(),
        },
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![driver],
        ..Default::default()
    };
    let env = make_env(15.0, 20.0, 1.0);
    let err = ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0)
        .expect_err("a slab domain has no Wall face");
    assert!(err.to_string().contains("Wall"), "{err}");

    // A Kiva ground driver with no GroundInterface coupling would be driven
    // one-way with no HARES flux; construction rejects it naming the driver.
    let setup = kiva_setup(
        domain_config(0.0),
        GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
        1.0,
    );
    let floor_driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ground_domains: vec![setup],
        ..ThermalSolverConfig::new(ZONE)
    };
    let (c_a, c_b) = (10.0_f64, 200_000.0_f64);
    let model = StateSpaceModel::from_continuous(
        &DMatrix::from_row_slice(1, 1, &[-c_a / c_b]),
        &DMatrix::from_row_slice(1, 2, &[c_a / c_b, 1.0 / c_b]),
        DT_S,
        &OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: Vec::new(),
        },
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![floor_driver],
        ..Default::default()
    };
    let err = ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0)
        .expect_err("an unwired Kiva driver must fail closed");
    assert!(err.to_string().contains("GroundInterface"), "{err}");
}

fn build_cross_source_kiva_solver(
    with_floor_buoyancy: bool,
    with_kiva_lwr_surface: bool,
) -> (ThermalSolver, EnvironmentState) {
    let driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let setup = kiva_setup(
        domain_config(0.0),
        GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
        1.0,
    );
    let interior_convection_surfaces = if with_floor_buoyancy {
        vec![InteriorConvectionSurface {
            surface_input_col: 1,
            zone_state_row: 0,
            zone_input_col: 2,
            diagnostic_index: None,
            area_m2: AREA_M2,
            tilt_deg: 180.0,
            h_static_w_m2_k: 0.948,
            r_th_k_w: 0.01,
            temp_from_state: vec![(0, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }]
    } else {
        Vec::new()
    };
    let exterior_surfaces = if with_kiva_lwr_surface {
        vec![ExteriorSurfaceInfo {
            surface_id: 1,
            state_index: 0,
            input_index: 1,
            area_m2: 10.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.7,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 0.0,
            sky_dome_factor: 0.5,
        }]
    } else {
        Vec::new()
    };
    let mut lwr_surfaces = vec![InteriorSurfaceInfo {
        state_index: 0,
        input_index: 1,
        area_m2: 10.0,
        emissivity: 0.9,
        radiation_frac: 1.0,
        rad_res_k_w: 0.1,
        solar_absorptance: 0.7,
        is_floor: true,
        tilt_deg: 180.0,
        azimuth_deg: 0.0,
        driving_temp: with_kiva_lwr_surface.then_some(DrivingTemp::Ground(driver)),
    }];
    if with_kiva_lwr_surface {
        lwr_surfaces.push(InteriorSurfaceInfo {
            state_index: 0,
            input_index: 2,
            area_m2: 10.0,
            emissivity: 0.9,
            radiation_frac: 1.0,
            rad_res_k_w: 0.1,
            solar_absorptance: 0.7,
            is_floor: false,
            tilt_deg: 90.0,
            azimuth_deg: 0.0,
            driving_temp: None,
        });
    }
    let mut lwr_zone = InteriorLwrZoneConfig {
        zone_id: ZONE,
        surfaces: lwr_surfaces,
        scriptf: None,
    };
    if with_kiva_lwr_surface {
        lwr_zone.compute_scriptf();
    }
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        interior_lwr_method: InteriorLwrMethod::ScriptF,
        exterior_surfaces,
        interior_lwr_zones: vec![lwr_zone],
        interior_convection_surfaces,
        ground_domains: vec![setup],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index: 0,
            conductance_w_k: 10.0,
            reconstruction: Some(GroundInterfaceReconstruction {
                temp_from_state: vec![(0, 1.0)],
                temp_from_ext: Vec::new(),
                cross_sources: vec![(1, 0.5)],
            }),
        }],
        boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
            zone_id: ZONE,
            ua_w_k: 10.0,
            driving_temp: DrivingTemp::Ground(driver),
            category: BoundaryCategory::Floor,
            surface_id: None,
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let a_c = DMatrix::from_row_slice(1, 1, &[-10.0 / 200_000.0]);
    let b_c = DMatrix::from_row_slice(1, 3, &[10.0 / 200_000.0, 0.0, 1.0 / 200_000.0]);
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: Vec::new(),
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![driver],
        c_zone_j_k: HashMap::from([(ZONE, 200_000.0)]),
        ..Default::default()
    };
    let mut env = common::floor_buoyancy_env(10.0, 10.0);
    env.time_res = ChronoDuration::seconds(DT_S as i64);
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 10.0).unwrap();
    (solver, env)
}

fn radiant_ports(w: f64) -> PortSlots {
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.radiant_gain_w = w;
    PortSlots {
        thermal: vec![acc],
        ..Default::default()
    }
}

fn sensible_ports(w: f64) -> PortSlots {
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.sensible_gain_w = w;
    PortSlots {
        thermal: vec![acc],
        ..Default::default()
    }
}

/// Single-slab cross-source fixture with the floor-buoyancy projection active
/// from the initial zone temperature. Inputs: 0 = Kiva driver, 1 = floor
/// surface source (also the buoyancy transfer surface column), 2 = zone
/// sensible input, 3 = optional cross-source column. Passing `cross_source_col
/// = 1` couples buoyancy to a Kiva-referenced column; `cross_source_col = 3`
/// keeps the active buoyancy transfer on columns no Kiva interface reads.
fn build_buoyancy_kiva_solver(cross_source_col: usize) -> (ThermalSolver, EnvironmentState) {
    let driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let setup = kiva_setup(
        domain_config(0.0),
        GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
        1.0,
    );
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        interior_convection_surfaces: vec![InteriorConvectionSurface {
            surface_input_col: 1,
            zone_state_row: 0,
            zone_input_col: 2,
            diagnostic_index: None,
            area_m2: AREA_M2,
            tilt_deg: 180.0,
            h_static_w_m2_k: 0.948,
            r_th_k_w: 0.01,
            temp_from_state: vec![(1, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }],
        ground_domains: vec![setup],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index: 0,
            conductance_w_k: 10.0,
            reconstruction: Some(GroundInterfaceReconstruction {
                temp_from_state: vec![(0, 1.0)],
                temp_from_ext: Vec::new(),
                cross_sources: vec![(cross_source_col, 0.5)],
            }),
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let a_c = DMatrix::from_row_slice(2, 2, &[-20.0 / 200_000.0, 0.0, 0.0, -20.0 / 200_000.0]);
    let b_c = DMatrix::from_row_slice(
        2,
        4,
        &[
            10.0 / 200_000.0,
            0.0,
            1.0 / 200_000.0,
            0.0,
            0.0,
            1.0 / 200_000.0,
            0.0,
            0.0,
        ],
    );
    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
        input_to_output: Vec::new(),
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![driver],
        c_zone_j_k: HashMap::from([(ZONE, 200_000.0)]),
        node_capacitances: HashMap::from([
            (hares_envelope::NodeId(0), 200_000.0),
            (hares_envelope::NodeId(1), 200_000.0),
        ]),
        node_index: HashMap::from([
            (hares_envelope::NodeId(0), 0),
            (hares_envelope::NodeId(1), 1),
        ]),
        ..Default::default()
    };
    let mut env = common::floor_buoyancy_env(10.0, 10.0);
    env.time_res = ChronoDuration::seconds(DT_S as i64);
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 10.0).unwrap();
    let solver = solver
        .clone_with_state(&[10.0, 100.0])
        .expect("assembly-time reference with a warm slab state");
    (solver, env)
}

/// Expected coupled Kiva driver temperature [C] for the cross-source fixture:
/// `G_soil * T_soil + G_iface * (T_state + 0.5 * source)`, over the coupled
/// denominator.
fn expected_cross_source_driver_c(solver: &ThermalSolver, source_w: f64) -> f64 {
    let domain = solver.ground_domain(0).unwrap();
    let soil_temperature_c = domain
        .face_cell_temperature_c(FoundationFace::Floor)
        .unwrap();
    let soil_conductance = domain
        .face_flux_conductance_w_k(FoundationFace::Floor)
        .unwrap();
    let state_temp_c = solver.state_vector()[0];
    (soil_conductance * soil_temperature_c + 10.0 * (state_temp_c + 0.5 * source_w))
        / (soil_conductance + 10.0)
}

#[test]
fn refresh_prepared_port_inputs_refreshes_cross_source_driven_kiva_driver() {
    let (mut refreshed, env) = build_cross_source_kiva_solver(true, false);
    let (mut direct, _) = build_cross_source_kiva_solver(true, false);
    let empty = radiant_ports(0.0);
    refreshed
        .prepare_inputs(&empty, &env)
        .expect("blank prepare");
    let before = refreshed.snapshot_state();
    assert!(
        !before.floor_buoyancy_pre_u.is_empty(),
        "the production-shaped fixture must use the floor-buoyancy background"
    );
    let soil_temperature_c = refreshed
        .ground_domain(0)
        .unwrap()
        .face_cell_temperature_c(FoundationFace::Floor)
        .unwrap();
    let soil_conductance = refreshed
        .ground_domain(0)
        .unwrap()
        .face_flux_conductance_w_k(FoundationFace::Floor)
        .unwrap();
    let state_temp_c = refreshed.state_vector()[0];
    let expected = |u_source: f64| {
        (soil_conductance * soil_temperature_c + 10.0 * (state_temp_c + 0.5 * u_source))
            / (soil_conductance + 10.0)
    };
    assert!(
        (before.floor_buoyancy_pre_u[0] - expected(before.floor_buoyancy_pre_u[1])).abs() < 1e-9,
        "prepare must solve the coupled node temperature consistently"
    );

    let ports = radiant_ports(100.0);
    assert!(
        refreshed
            .refresh_prepared_port_inputs(&ports, &env)
            .expect("the refresh returns"),
        "the changed port gain refreshes the prepared background"
    );
    let after = refreshed.snapshot_state();
    assert!(
        (after.floor_buoyancy_pre_u[1] - before.floor_buoyancy_pre_u[1]).abs() > 1.0,
        "the port gain must reach the cross-source input column"
    );

    direct.prepare_inputs(&ports, &env).expect("direct prepare");
    let direct_pre = direct.snapshot_state().floor_buoyancy_pre_u;
    assert!(
        (after.floor_buoyancy_pre_u[0] - expected(after.floor_buoyancy_pre_u[1])).abs() < 1e-9,
        "refresh must re-solve the Kiva driver temperature for the updated cross source: \
         background ground column {} C vs consistent {} C (fresh prepare gives {} C)",
        after.floor_buoyancy_pre_u[0],
        expected(after.floor_buoyancy_pre_u[1]),
        direct_pre[0],
    );
}

#[test]
fn refresh_prepared_port_inputs_refreshes_cross_source_driver_without_floor_buoyancy() {
    let (mut solver, env) = build_cross_source_kiva_solver(false, false);
    let empty = radiant_ports(0.0);
    solver.prepare_inputs(&empty, &env).expect("blank prepare");
    let before = solver.snapshot_state();
    assert!(
        before.floor_buoyancy_pre_u.is_empty(),
        "the fixture must use the no-floor-buoyancy background"
    );
    assert!(
        (before.last_u[0] - expected_cross_source_driver_c(&solver, before.last_u[1])).abs() < 1e-9,
        "prepare must solve the coupled node temperature consistently"
    );

    let ports = radiant_ports(100.0);
    assert!(
        solver
            .refresh_prepared_port_inputs(&ports, &env)
            .expect("the refresh returns"),
        "the changed port gain refreshes the prepared background"
    );
    let after = solver.snapshot_state();
    assert!(
        (after.last_u[1] - before.last_u[1]).abs() > 1.0,
        "the port gain must reach the cross-source input column"
    );
    assert!(
        (after.last_u[0] - expected_cross_source_driver_c(&solver, after.last_u[1])).abs() < 1e-9,
        "refresh must re-solve the Kiva driver on the last_u background: got {} C, consistent {} C",
        after.last_u[0],
        expected_cross_source_driver_c(&solver, after.last_u[1]),
    );
}

#[test]
fn refresh_prepared_port_inputs_failure_is_atomic_and_retryable() {
    for retain_late_delta in [false, true] {
        let (mut solver, env) = build_cross_source_kiva_solver(true, false);
        let empty = radiant_ports(0.0);
        let late_ports = radiant_ports(100.0);
        solver.prepare_inputs(&empty, &env).expect("blank prepare");
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate(&late_ports, &env, &mut out)
            .expect("integrate the late port gain");
        solver
            .prepare_inputs(&empty, &env)
            .expect("prepare the next blank step with the late delta");
        let before = solver.snapshot_state();
        assert_eq!(before.input_phase, ThermalInputPhase::Prepared);
        assert!(
            before
                .late_non_hvac_port_input_delta
                .iter()
                .any(|&delta| delta != 0.0),
            "the fixture must seed a non-zero late-arrival delta"
        );
        assert!(
            !before.floor_buoyancy_pre_u.is_empty(),
            "the fixture must use the floor-buoyancy background"
        );
        let bad_ports = radiant_ports(f64::INFINITY);
        for attempt in 0..2 {
            let err = if retain_late_delta {
                solver
                    .refresh_prepared_port_inputs_retaining_late_delta(&bad_ports, &env)
                    .expect_err("non-finite cross-source port must fail")
            } else {
                solver
                    .refresh_prepared_port_inputs(&bad_ports, &env)
                    .expect_err("non-finite cross-source port must fail")
            };
            assert!(
                matches!(err, HaresError::Envelope(_)),
                "attempt {attempt}: expected HaresError::Envelope, got {err:?}"
            );
            assert_snapshot_bitwise_eq(&solver.snapshot_state(), &before);
        }

        let good_ports = radiant_ports(100.0);
        let changed = if retain_late_delta {
            solver
                .refresh_prepared_port_inputs_retaining_late_delta(&good_ports, &env)
                .expect("a valid retry succeeds")
        } else {
            solver
                .refresh_prepared_port_inputs(&good_ports, &env)
                .expect("a valid retry succeeds")
        };
        assert!(changed, "the valid retry refreshes the prepared background");
        let after = solver.snapshot_state();
        assert!(
            (after.floor_buoyancy_pre_u[0]
                - expected_cross_source_driver_c(&solver, after.floor_buoyancy_pre_u[1]))
            .abs()
                < 1e-9,
            "the retry must commit a consistent coupled Kiva driver"
        );
        let has_late_delta = after
            .late_non_hvac_port_input_delta
            .iter()
            .any(|&delta| delta != 0.0);
        if retain_late_delta {
            assert!(
                has_late_delta,
                "Retain mode must preserve the non-zero late delta"
            );
        } else {
            assert!(!has_late_delta, "Clear mode must clear the late delta");
        }
    }
}

#[test]
fn ideal_capacity_refreshes_cross_source_driven_kiva_driver_after_late_delta() {
    let (mut late_solver, env) = build_cross_source_kiva_solver(true, false);
    let (mut direct_solver, _) = build_cross_source_kiva_solver(true, false);
    let empty = radiant_ports(0.0);
    let late_ports = radiant_ports(100.0);

    // Step 1: advance both solvers with identical integrate ports so their
    // post-step state x and Kiva soil temperatures match, while `late_solver`
    // records the 100 W radiant gain as a non-zero late-arrival delta.
    late_solver
        .prepare_inputs(&empty, &env)
        .expect("late solver step 1 prepare");
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    late_solver
        .integrate(&late_ports, &env, &mut out)
        .expect("late solver step 1 integrate");

    direct_solver
        .prepare_inputs(&late_ports, &env)
        .expect("direct solver step 1 prepare");
    let mut direct_out = DomainUpdate::empty(hares_types::THERMAL);
    direct_solver
        .integrate(&late_ports, &env, &mut direct_out)
        .expect("direct solver step 1 integrate");

    // Step 2: `late_solver` prepares blank ports and carries the 100 W gain
    // via `late_non_hvac_port_input_delta`; `direct_solver` prepares 100 W
    // directly with zero late delta. Both represent the same background.
    late_solver
        .prepare_inputs(&empty, &env)
        .expect("late solver step 2 prepare");
    direct_solver
        .prepare_inputs(&late_ports, &env)
        .expect("direct solver step 2 prepare");

    let target_c = 20.0;
    let late_capacity_w = late_solver.solve_ideal_capacity_for_target(ZONE, target_c);
    let direct_capacity_w = direct_solver.solve_ideal_capacity_for_target(ZONE, target_c);
    assert!(
        (late_capacity_w - direct_capacity_w).abs() < 1e-6,
        "ideal capacity with a late-delta cross-source gain must match direct prepare: \
         late-delta {late_capacity_w} W vs direct {direct_capacity_w} W"
    );
}

#[test]
fn non_finite_cross_source_port_returns_envelope_error_without_panicking() {
    let (mut solver, env) = build_cross_source_kiva_solver(true, false);
    let before = solver.snapshot_state();
    let bad_ports = radiant_ports(f64::INFINITY);

    let err = solver
        .prepare_inputs(&bad_ports, &env)
        .expect_err("non-finite cross-source port must return a typed error, not panic");
    assert!(
        matches!(err, HaresError::Envelope(_)),
        "expected HaresError::Envelope, got {err:?}"
    );
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &before);
}

#[test]
fn design_day_autosizing_executes_kiva_cross_source_floor_buoyancy_path() {
    let (solver, _env) = build_buoyancy_kiva_solver(1);
    let before = solver.snapshot_state();
    let capacity = solver
        .autosize_design_day_heating(ZONE, 20.0, -10.0)
        .expect("design-day heating must execute the Kiva cross-source floor-buoyancy path");
    assert!(
        capacity.is_finite() && capacity > 0.0,
        "heating design-day capacity must be finite and positive, got {capacity}"
    );
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &before);
}

#[test]
fn non_finite_kiva_interior_lwr_input_returns_envelope_error_without_panicking() {
    let (mut solver, mut env) = build_cross_source_kiva_solver(false, true);
    let before = solver.snapshot_state();
    env.weather.solar_irradiance.push(SurfaceIrradiance {
        surface_id: 1,
        direct_w_m2: f64::INFINITY,
        diffuse_w_m2: 0.0,
        reflected_w_m2: 0.0,
        angle_of_incidence_rad: 0.0,
    });
    let empty = radiant_ports(0.0);

    let err = solver
        .prepare_inputs(&empty, &env)
        .expect_err("non-finite Kiva interior LWR input must return a typed error, not panic");
    assert!(
        matches!(err, HaresError::Envelope(_)),
        "expected HaresError::Envelope, got {err:?}"
    );
    assert_snapshot_bitwise_eq(&solver.snapshot_state(), &before);
}

/// Two-slab cross-source fixture: two Kiva ground domains, each driven by its
/// own massless floor interface with a cross-source reconstruction term, plus
/// a floor-buoyancy surface writing the shared source column. The
/// profiling-gated Kiva ground counters are measured here so per-step domain
/// advances and coupled-driver refreshes are exercised on the multi-domain
/// path.
#[cfg(feature = "profiling")]
fn build_two_domain_cross_source_kiva_solver() -> (ThermalSolver, EnvironmentState) {
    let drivers = [
        GroundDriver::kiva_interface(0, FoundationFace::Floor),
        GroundDriver::kiva_interface(1, FoundationFace::Floor),
    ];
    let setup = kiva_setup(
        domain_config(0.0),
        GroundDomainInitialization::ApproximateHarmonic(harmonic_constant(10.0)),
        1.0,
    );
    let reconstruction = GroundInterfaceReconstruction {
        temp_from_state: vec![(0, 1.0)],
        temp_from_ext: Vec::new(),
        cross_sources: vec![(1, 0.5)],
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        interior_convection_surfaces: vec![InteriorConvectionSurface {
            surface_input_col: 1,
            zone_state_row: 0,
            zone_input_col: 2,
            diagnostic_index: None,
            area_m2: AREA_M2,
            tilt_deg: 180.0,
            h_static_w_m2_k: 0.948,
            r_th_k_w: 0.01,
            temp_from_state: vec![(0, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }],
        ground_domains: vec![setup.clone(), setup],
        ground_interfaces: vec![
            GroundInterface {
                driver: drivers[0],
                state_index: 0,
                conductance_w_k: 10.0,
                reconstruction: Some(reconstruction.clone()),
            },
            GroundInterface {
                driver: drivers[1],
                state_index: 0,
                conductance_w_k: 10.0,
                reconstruction: Some(reconstruction),
            },
        ],
        ..ThermalSolverConfig::new(ZONE)
    };
    let a_c = DMatrix::from_row_slice(1, 1, &[-20.0 / 200_000.0]);
    let b_c = DMatrix::from_row_slice(
        1,
        4,
        &[10.0 / 200_000.0, 0.0, 1.0 / 200_000.0, 10.0 / 200_000.0],
    );
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: Vec::new(),
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        ground_temp_input_indices: vec![0, 3],
        ground_drivers: drivers.to_vec(),
        c_zone_j_k: HashMap::from([(ZONE, 200_000.0)]),
        ..Default::default()
    };
    let mut env = common::floor_buoyancy_env(10.0, 10.0);
    env.time_res = ChronoDuration::seconds(DT_S as i64);
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 10.0).unwrap();
    (solver, env)
}

#[cfg(feature = "profiling")]
#[test]
fn kiva_ground_counters_stay_zero_without_kiva_ground_work() {
    let mut solver = common::design_day_solver_with_opaque_surface(None, 0.8);
    let mut env = common::design_day_env(21.0, -10.0, -10.0);
    env.time_res = ChronoDuration::seconds(3600);
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    solver.prepare_inputs(&p, &env).expect("prepare");
    solver.integrate(&p, &env, &mut out).expect("integrate");

    assert_eq!(
        solver.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "a solver with no Kiva domains or drivers must not report Kiva ground work"
    );
}

#[cfg(feature = "profiling")]
#[test]
fn kiva_ground_counters_exclude_construction_driver_solves() {
    let (solver, _env) = build_cross_source_kiva_solver(false, true);

    assert_eq!(
        solver.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "initialization must not offset the per-step work counters"
    );
}

#[cfg(feature = "profiling")]
#[test]
fn kiva_ground_counters_track_single_domain_steps_and_reset() {
    let (mut solver, env, _info) = build_solver(
        InterfacePath::DirectZone,
        false,
        InitializationKind::ApproximateHarmonic,
        None,
    )
    .unwrap();
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    assert_eq!(
        solver.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "a fresh solver starts with zeroed Kiva ground counters"
    );

    const STEPS: usize = 3;
    for _ in 0..STEPS {
        solver.prepare_inputs(&p, &env).expect("prepare");
        solver.integrate(&p, &env, &mut out).expect("integrate");
    }
    let after = solver.kiva_ground_counters();
    // Baseline per-step work on the single-domain fixture: one committed ADI
    // advance and one coupled driver re-solve during prepare's input build
    // (integrate adopts the prepared build).
    assert_eq!(
        after.domain_advances, STEPS,
        "one committed domain advance per stepped step"
    );
    assert_eq!(
        after.coupled_driver_refreshes, STEPS,
        "one coupled refresh per step's prepare input build"
    );

    // The reset surface is the assembly-time reference: `clone_with_state`
    // runs the same reset that clears `ideal_capacity_counters`, so the
    // cloned reference must carry zeroed Kiva ground counters.
    let state = solver.state_vector().to_vec();
    let reset = solver.clone_with_state(&state).expect("clone with state");
    assert_eq!(
        reset.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "the reset reference must zero every Kiva ground counter"
    );
}

#[cfg(feature = "profiling")]
#[test]
fn kiva_ground_counters_track_two_domain_cross_source_steps_and_reset() {
    let (mut solver, env) = build_two_domain_cross_source_kiva_solver();
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    assert_eq!(
        solver.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "a fresh solver starts with zeroed Kiva ground counters"
    );

    const STEPS: usize = 3;
    for _ in 0..STEPS {
        solver.prepare_inputs(&p, &env).expect("prepare");
        solver.integrate(&p, &env, &mut out).expect("integrate");
    }
    let after = solver.kiva_ground_counters();
    // Per-step work on the two-slab cross-source fixture: both domains
    // advance every step, the environment-half solve refreshes the coupled
    // drivers once on the prepare miss, and the post-port and post-projection
    // refresh sites skip because the blank ports and inactive interior
    // convection leave every coupled refresh column bitwise unchanged (the
    // integrate build adopts the coherent environment-half capture).
    assert_eq!(
        after.domain_advances,
        2 * STEPS,
        "both domains commit an advance per stepped step"
    );
    assert_eq!(
        after.coupled_driver_refreshes, STEPS,
        "one environment-half coupled refresh per step; unchanged follow-up sites skip"
    );

    // The reset surface is the assembly-time reference: `clone_with_state`
    // runs the same reset that clears `ideal_capacity_counters`, so the
    // cloned reference must carry zeroed Kiva ground counters.
    let state = solver.state_vector().to_vec();
    let reset = solver.clone_with_state(&state).expect("clone with state");
    assert_eq!(
        reset.kiva_ground_counters(),
        KivaGroundCounters::default(),
        "the reset reference must zero every Kiva ground counter"
    );
}

#[cfg(feature = "profiling")]
#[test]
fn kiva_coupled_refresh_skips_unchanged_env_cache_miss_and_integrate_hit() {
    let fixtures = [
        (
            "single-slab cross-source with floor buoyancy",
            build_cross_source_kiva_solver(true, false),
            1usize,
        ),
        (
            "two-slab cross-source",
            build_two_domain_cross_source_kiva_solver(),
            2usize,
        ),
    ];
    for (label, (mut solver, env), domain_count) in fixtures {
        let p = ports();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        solver.prepare_inputs(&p, &env).expect("prepare");
        let after_prepare = solver.kiva_ground_counters();
        assert_eq!(
            after_prepare.coupled_driver_refreshes, 1,
            "{label}: the environment-half solve is the only refresh on an unchanged prepare miss"
        );
        assert_eq!(
            after_prepare.domain_advances, 0,
            "{label}: prepare commits no soil advance"
        );

        solver.integrate(&p, &env, &mut out).expect("integrate");
        let after_integrate = solver.kiva_ground_counters();
        assert_eq!(
            after_integrate.coupled_driver_refreshes, 1,
            "{label}: the integrate hit adopts the environment capture without re-solving"
        );
        assert_eq!(
            after_integrate.domain_advances, domain_count,
            "{label}: integrate commits one advance per domain"
        );
    }
}

#[test]
fn active_buoyancy_disjoint_from_kiva_columns_skips_coupled_refresh() {
    let (mut solver, env) = build_buoyancy_kiva_solver(3);
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    solver.prepare_inputs(&p, &env).expect("prepare");
    let prepared = solver.snapshot_state();
    assert_ne!(
        prepared.last_u[1].to_bits(),
        prepared.floor_buoyancy_pre_u[1].to_bits(),
        "the fixture must engage an active buoyancy transfer on the surface column"
    );
    assert_eq!(
        prepared.last_u[2].to_bits(),
        (prepared.floor_buoyancy_pre_u[2]
            + (prepared.floor_buoyancy_pre_u[1] - prepared.last_u[1]))
            .to_bits(),
        "the active transfer must be equal and opposite across the surface and zone columns"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        1,
        "active buoyancy on columns no Kiva interface reads must not trigger a refresh"
    );

    solver.integrate(&p, &env, &mut out).expect("integrate");
    let integrated = solver.snapshot_state();
    assert_ne!(
        integrated.last_u[1].to_bits(),
        integrated.floor_buoyancy_pre_u[1].to_bits(),
        "the integrate path must also engage the active buoyancy transfer"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        1,
        "the integrate buoyancy projection on non-Kiva columns must not refresh"
    );
}

#[test]
fn active_buoyancy_on_kiva_column_refreshes_coupled_driver() {
    let (mut solver, env) = build_buoyancy_kiva_solver(1);
    let p = ports();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    solver.prepare_inputs(&p, &env).expect("prepare");
    let prepared = solver.snapshot_state();
    let buoyancy_delta = prepared.last_u[1] - prepared.floor_buoyancy_pre_u[1];
    assert!(
        buoyancy_delta != 0.0 && buoyancy_delta.is_finite(),
        "the fixture must engage an active buoyancy transfer on the referenced column"
    );
    let expected_post_buoyancy = expected_cross_source_driver_c(&solver, prepared.last_u[1]);
    assert!(
        (prepared.last_u[0] - expected_post_buoyancy).abs() < 1e-9,
        "the coupled driver must re-solve against the buoyancy-corrected source: got {}, expected {}",
        prepared.last_u[0],
        expected_post_buoyancy,
    );
    let expected_pre_buoyancy =
        expected_cross_source_driver_c(&solver, prepared.floor_buoyancy_pre_u[1]);
    assert!(
        (solver.component_gains().driving_ground_temp_c - expected_pre_buoyancy).abs() < 1e-9,
        "the component diagnostic must mirror the pre-buoyancy coupled driver: got {}, expected {}",
        solver.component_gains().driving_ground_temp_c,
        expected_pre_buoyancy,
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        2,
        "prepare must solve the environment half and then re-solve the active buoyancy change"
    );

    let soil_before = solver
        .ground_domain(0)
        .unwrap()
        .face_cell_temperature_c(FoundationFace::Floor)
        .unwrap();
    let soil_conductance_before = solver
        .ground_domain(0)
        .unwrap()
        .face_flux_conductance_w_k(FoundationFace::Floor)
        .unwrap();
    let state_before = solver.state_vector()[0];
    let expected_integrate_driver = |source_w: f64| {
        (soil_conductance_before * soil_before + 10.0 * (state_before + 0.5 * source_w))
            / (soil_conductance_before + 10.0)
    };
    solver.integrate(&p, &env, &mut out).expect("integrate");
    let integrated = solver.snapshot_state();
    let integrate_delta = integrated.last_u[1] - integrated.floor_buoyancy_pre_u[1];
    assert!(
        integrate_delta != 0.0 && integrate_delta.is_finite(),
        "the integrate path must engage an active buoyancy transfer on the referenced column"
    );
    assert!(
        (integrated.last_u[0] - expected_integrate_driver(integrated.last_u[1])).abs() < 1e-9,
        "the integrated coupled driver must match the buoyancy-corrected source: got {}, expected {}",
        integrated.last_u[0],
        expected_integrate_driver(integrated.last_u[1]),
    );
    assert!(
        (solver.component_gains().driving_ground_temp_c
            - expected_integrate_driver(integrated.floor_buoyancy_pre_u[1]))
        .abs()
            < 1e-9,
        "the integrated component diagnostic must mirror the pre-buoyancy coupled driver"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        3,
        "integrate must refresh only after its active buoyancy change on the referenced column"
    );
}

#[test]
fn refresh_prepared_port_inputs_filters_coupled_refresh_by_referenced_columns() {
    let (mut solver, env) = build_cross_source_kiva_solver(true, false);
    let empty = radiant_ports(0.0);
    solver.prepare_inputs(&empty, &env).expect("blank prepare");
    let before = solver.snapshot_state();

    let sensible = sensible_ports(100.0);
    assert!(
        solver
            .refresh_prepared_port_inputs(&sensible, &env)
            .expect("sensible refresh"),
        "a changed non-Kiva port must still update the prepared background"
    );
    let after_sensible = solver.snapshot_state();
    assert!(
        (after_sensible.floor_buoyancy_pre_u[2] - before.floor_buoyancy_pre_u[2]).abs() > 1.0,
        "the non-Kiva port gain must reach the zone input column"
    );
    assert_eq!(
        after_sensible.floor_buoyancy_pre_u[0].to_bits(),
        before.floor_buoyancy_pre_u[0].to_bits(),
        "the coupled driver must stay unchanged when no referenced column changes"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        1,
        "a non-Kiva port refresh must not re-solve the coupled drivers"
    );

    let radiant = radiant_ports(100.0);
    assert!(
        solver
            .refresh_prepared_port_inputs(&radiant, &env)
            .expect("radiant refresh"),
        "a changed Kiva cross-source port refreshes the background"
    );
    let after_radiant = solver.snapshot_state();
    assert!(
        (after_radiant.floor_buoyancy_pre_u[0]
            - expected_cross_source_driver_c(&solver, after_radiant.floor_buoyancy_pre_u[1]))
        .abs()
            < 1e-9,
        "the Kiva cross-source port change must re-solve the coupled driver"
    );
    #[cfg(feature = "profiling")]
    assert_eq!(
        solver.kiva_ground_counters().coupled_driver_refreshes,
        2,
        "a referenced port change must re-solve the coupled drivers"
    );
}

#[test]
fn ideal_capacity_filters_late_delta_coupled_refresh_by_referenced_columns() {
    for (ports, expect_refresh) in [(sensible_ports(100.0), false), (radiant_ports(100.0), true)] {
        #[cfg(not(feature = "profiling"))]
        let _ = expect_refresh;
        let (mut late_solver, env) = build_cross_source_kiva_solver(false, false);
        let (mut direct_solver, _) = build_cross_source_kiva_solver(false, false);
        let empty = radiant_ports(0.0);

        late_solver
            .prepare_inputs(&empty, &env)
            .expect("late solver step 1 prepare");
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        late_solver
            .integrate(&ports, &env, &mut out)
            .expect("late solver step 1 integrate");
        direct_solver
            .prepare_inputs(&ports, &env)
            .expect("direct solver step 1 prepare");
        let mut direct_out = DomainUpdate::empty(hares_types::THERMAL);
        direct_solver
            .integrate(&ports, &env, &mut direct_out)
            .expect("direct solver step 1 integrate");

        late_solver
            .prepare_inputs(&empty, &env)
            .expect("late solver step 2 prepare");
        direct_solver
            .prepare_inputs(&ports, &env)
            .expect("direct solver step 2 prepare");

        #[cfg(feature = "profiling")]
        let refreshes_before = late_solver.kiva_ground_counters().coupled_driver_refreshes;
        let late_capacity = late_solver.solve_ideal_capacity_for_target(ZONE, 20.0);
        let direct_capacity = direct_solver.solve_ideal_capacity_for_target(ZONE, 20.0);
        assert!(
            (late_capacity - direct_capacity).abs() < 1e-6,
            "late-delta capacity must match a direct prepare: late {late_capacity} W vs direct {direct_capacity} W"
        );
        #[cfg(feature = "profiling")]
        {
            let refreshes_after = late_solver.kiva_ground_counters().coupled_driver_refreshes;
            if expect_refresh {
                assert!(
                    refreshes_after > refreshes_before,
                    "a late delta on a referenced column must re-solve the coupled drivers"
                );
            } else {
                assert_eq!(
                    refreshes_after, refreshes_before,
                    "a late delta on an unreferenced column must not re-solve the coupled drivers"
                );
            }
        }
    }
}
