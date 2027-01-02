//! Zero-allocation witness for the thermal solver hot loop with an active
//! two-way Kiva ground domain, a full-column Woodbury ZOH coupling, and
//! repeated ideal-capacity trial solves.
//!
//! This file is a separate test binary because `#[global_allocator]` applies
//! to the whole binary and would interfere with other tests.

use std::collections::HashMap;

use hares_envelope::{
    GroundDomainInitialization, GroundDriver, GroundInterface, GroundInterfaceReconstruction,
    InfiltrationMethod, InteriorConvectionSurface, InteriorLwrMethod, InteriorLwrZoneConfig,
    InteriorSurfaceInfo, KivaGroundDomainConfig, OutputMapping, StateSpaceModel, StateSpaceWiring,
    ThermalSolver, ThermalSolverConfig,
};
use hares_physics::kiva_2d::{FoundationFace, GroundDomain2DConfig, HarmonicWeather};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{DomainUpdate, PortSlots, ThermalAccumulator, ZoneId};
use nalgebra::DMatrix;

mod common;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const ZONE: ZoneId = ZoneId(1);
const DT_S: f64 = 60.0;
const CONDUCTANCE_W_K: f64 = 20.0;
const ZONE_CAPACITANCE_J_K: f64 = 200_000.0;

fn kiva_zero_alloc_solver() -> (ThermalSolver, hares_types::EnvironmentState, PortSlots) {
    let env = {
        let mut env = common::floor_buoyancy_env(20.0, 10.0);
        env.time_res = chrono::Duration::seconds(DT_S as i64);
        env.zones[0].volume_m3 = 129.6;
        env.weather.wind_speed_m_s = 1.0;
        env.weather.ground_t_mean_c = 10.0;
        env.weather.ground_t_amplitude_c = 0.0;
        env
    };
    let a_c = DMatrix::from_row_slice(1, 1, &[-CONDUCTANCE_W_K / ZONE_CAPACITANCE_J_K]);
    let b_c = DMatrix::from_row_slice(
        1,
        2,
        &[
            CONDUCTANCE_W_K / ZONE_CAPACITANCE_J_K,
            1.0 / ZONE_CAPACITANCE_J_K,
        ],
    );
    let model = StateSpaceModel::from_continuous(
        &a_c,
        &b_c,
        DT_S,
        &OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: Vec::new(),
        },
    )
    .expect("model");
    let driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: Vec::new(),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![driver],
        c_zone_j_k: HashMap::from([(ZONE, ZONE_CAPACITANCE_J_K)]),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })],
        ground_domains: vec![KivaGroundDomainConfig {
            domain: GroundDomain2DConfig::new(48.0, 28.0, 0.0, 1.5, 0.05, 10.0),
            initialization: GroundDomainInitialization::ApproximateHarmonic(HarmonicWeather {
                mean_ground_temp_c: 10.0,
                amplitude_c: 0.0,
                phase_day: 35.0,
                day_of_year: 1.0,
            }),
            floor_surface_resistance_m2_k_w: 0.17,
            wall_surface_resistance_m2_k_w: 0.17,
            local_wind_factor: 1.0,
        }],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index: 0,
            conductance_w_k: CONDUCTANCE_W_K,
            reconstruction: None,
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0).expect("solver");
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    (solver, env, ports)
}

fn cross_source_kiva_zero_alloc_solver() -> (ThermalSolver, hares_types::EnvironmentState, PortSlots)
{
    let env = {
        let mut env = common::floor_buoyancy_env(20.0, 10.0);
        env.time_res = chrono::Duration::seconds(DT_S as i64);
        env.zones[0].volume_m3 = 129.6;
        env.weather.wind_speed_m_s = 1.0;
        env.weather.ground_t_mean_c = 10.0;
        env.weather.ground_t_amplitude_c = 0.0;
        env
    };
    let a_c = DMatrix::from_row_slice(1, 1, &[-CONDUCTANCE_W_K / ZONE_CAPACITANCE_J_K]);
    let b_c = DMatrix::from_row_slice(
        1,
        3,
        &[
            CONDUCTANCE_W_K / ZONE_CAPACITANCE_J_K,
            0.0,
            1.0 / ZONE_CAPACITANCE_J_K,
        ],
    );
    let model = StateSpaceModel::from_continuous(
        &a_c,
        &b_c,
        DT_S,
        &OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: Vec::new(),
        },
    )
    .expect("model");
    let driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        outdoor_temp_input_indices: Vec::new(),
        ground_temp_input_indices: vec![0],
        ground_drivers: vec![driver],
        c_zone_j_k: HashMap::from([(ZONE, ZONE_CAPACITANCE_J_K)]),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })],
        ground_domains: vec![KivaGroundDomainConfig {
            domain: GroundDomain2DConfig::new(48.0, 28.0, 0.0, 1.5, 0.05, 10.0),
            initialization: GroundDomainInitialization::ApproximateHarmonic(HarmonicWeather {
                mean_ground_temp_c: 10.0,
                amplitude_c: 0.0,
                phase_day: 35.0,
                day_of_year: 1.0,
            }),
            floor_surface_resistance_m2_k_w: 0.17,
            wall_surface_resistance_m2_k_w: 0.17,
            local_wind_factor: 1.0,
        }],
        ground_interfaces: vec![GroundInterface {
            driver,
            state_index: 0,
            conductance_w_k: CONDUCTANCE_W_K,
            reconstruction: Some(GroundInterfaceReconstruction {
                temp_from_state: vec![(0, 1.0)],
                temp_from_ext: Vec::new(),
                cross_sources: vec![(2, 0.5)],
            }),
        }],
        interior_convection_surfaces: vec![InteriorConvectionSurface {
            surface_input_col: 1,
            zone_state_row: 0,
            zone_input_col: 2,
            diagnostic_index: None,
            area_m2: 48.0,
            tilt_deg: 180.0,
            h_static_w_m2_k: 0.948,
            r_th_k_w: 0.01,
            temp_from_state: vec![(0, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 20.0).expect("solver");
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    (solver, env, ports)
}

#[test]
fn cross_source_kiva_refresh_and_late_delta_cycle_performs_zero_heap_allocations() {
    let (mut solver, env, empty_ports) = cross_source_kiva_zero_alloc_solver();
    let mut late_ports = empty_ports.clone();
    late_ports.thermal[0].sensible_gain_w = 100.0;
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    // Warm up lazy caches and scratch buffers outside the measured bracket.
    for _ in 0..2 {
        solver.prepare_inputs(&empty_ports, &env).expect("prepare");
        let capacity = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
        assert!(
            capacity.is_finite() && capacity > 0.0,
            "expected a finite positive non-fallback ideal capacity, got {capacity}"
        );
        let changed = solver
            .refresh_prepared_port_inputs(&late_ports, &env)
            .expect("refresh");
        assert!(
            changed,
            "the refresh updates the prepared cross-source ports"
        );
        solver
            .integrate(&empty_ports, &env, &mut out)
            .expect("integrate");
    }

    let before = thread_allocations().expect("the test installs the counting allocator");
    #[cfg(feature = "profiling")]
    let counters_before = solver.kiva_ground_counters();
    for _ in 0..10 {
        solver.prepare_inputs(&empty_ports, &env).expect("prepare");
        let capacity = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
        assert!(
            capacity.is_finite() && capacity > 0.0,
            "expected a finite positive non-fallback ideal capacity, got {capacity}"
        );
        let changed = solver
            .refresh_prepared_port_inputs(&late_ports, &env)
            .expect("refresh");
        assert!(
            changed,
            "the refresh updates the prepared cross-source ports"
        );
        solver
            .integrate(&empty_ports, &env, &mut out)
            .expect("integrate");
        // Reading the profiling-gated counters inside the measured bracket
        // proves the increments and the read itself stay allocation-free.
        #[cfg(feature = "profiling")]
        assert!(
            solver.kiva_ground_counters().domain_advances > counters_before.domain_advances,
            "the measured steps must commit Kiva ground advances"
        );
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let allocations = after - before;
    assert_eq!(
        allocations, 0,
        "cross-source Kiva refresh and late-delta ideal solves allocated {allocations} times across 10 steps"
    );
    let snapshot = solver.snapshot_state();
    assert!(
        snapshot.ideal_capacity_failure_counts.is_empty(),
        "ideal capacity solves must not degrade or fall back: {:?}",
        snapshot.ideal_capacity_failure_counts
    );
    assert!(
        !snapshot.floor_buoyancy_pre_u.is_empty(),
        "the fixture must exercise the floor-buoyancy background"
    );
}

#[test]
fn kiva_coupled_hot_loop_performs_zero_heap_allocations() {
    let (mut solver, env, ports) = kiva_zero_alloc_solver();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    // Warm up lazy caches and scratch buffers outside the measured bracket.
    solver.prepare_inputs(&ports, &env).expect("warmup prepare");
    for target in [20.0, 21.0, 22.0] {
        solver.solve_ideal_capacity_for_target(ZONE, target);
    }
    solver
        .integrate(&ports, &env, &mut out)
        .expect("warmup integrate");

    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..20 {
        solver.prepare_inputs(&ports, &env).expect("prepare");
        for target in [20.0, 21.0, 22.0] {
            solver.solve_ideal_capacity_for_target(ZONE, target);
        }
        solver.integrate(&ports, &env, &mut out).expect("integrate");
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let allocations = after - before;
    assert_eq!(
        allocations, 0,
        "prepare + ideal solves + integrate allocated {allocations} times across 20 Kiva-coupled steps"
    );
}

fn paired_basement_solvers(
    with_interior_lwr: bool,
) -> (
    ThermalSolver,
    ThermalSolver,
    hares_types::EnvironmentState,
    PortSlots,
) {
    let env = {
        let mut env = common::floor_buoyancy_env(20.0, 10.0);
        env.time_res = chrono::Duration::seconds(DT_S as i64);
        env.zones[0].volume_m3 = 250.0;
        env.weather.wind_speed_m_s = 2.0;
        env.weather.ground_t_mean_c = 10.0;
        env.weather.ground_t_amplitude_c = 0.0;
        env
    };
    let floor_g = 20.0;
    let wall_g = 15.0;
    let a_c = DMatrix::from_row_slice(1, 1, &[-(floor_g + wall_g) / ZONE_CAPACITANCE_J_K]);
    let b_c = DMatrix::from_row_slice(
        1,
        3,
        &[
            floor_g / ZONE_CAPACITANCE_J_K,
            wall_g / ZONE_CAPACITANCE_J_K,
            1.0 / ZONE_CAPACITANCE_J_K,
        ],
    );
    let output_mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: Vec::new(),
    };
    let kiva_model =
        StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &output_mapping).expect("kiva model");
    let legacy_model = kiva_model.clone();

    let floor_driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
    let wall_driver = GroundDriver::kiva_interface(0, FoundationFace::Wall);
    let kiva_wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        outdoor_temp_input_indices: Vec::new(),
        ground_temp_input_indices: vec![0, 1],
        ground_drivers: vec![floor_driver, wall_driver],
        c_zone_j_k: HashMap::from([(ZONE, ZONE_CAPACITANCE_J_K)]),
        ..Default::default()
    };
    let legacy_wiring = StateSpaceWiring {
        ground_drivers: vec![
            GroundDriver::LegacyKusuda { depth_m: 2.1336 },
            GroundDriver::LegacyKusuda { depth_m: 1.0668 },
        ],
        ..kiva_wiring.clone()
    };

    let interior_lwr_zones = if with_interior_lwr {
        let mut zone = InteriorLwrZoneConfig {
            zone_id: ZONE,
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 0,
                    input_index: 2,
                    area_m2: 60.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.5,
                    rad_res_k_w: 200.0,
                    solar_absorptance: 0.6,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 0,
                    input_index: 2,
                    area_m2: 60.0,
                    azimuth_deg: 180.0,
                    tilt_deg: 0.0,
                    emissivity: 0.9,
                    radiation_frac: 0.5,
                    rad_res_k_w: 200.0,
                    solar_absorptance: 0.6,
                    is_floor: true,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        zone.compute_scriptf();
        vec![zone]
    } else {
        Vec::new()
    };

    let legacy_config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })],
        interior_lwr_zones: interior_lwr_zones.clone(),
        interior_lwr_method: InteriorLwrMethod::StarMesh,
        ..ThermalSolverConfig::new(ZONE)
    };
    let kiva_config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })],
        interior_lwr_zones,
        interior_lwr_method: InteriorLwrMethod::StarMesh,
        ground_domains: vec![KivaGroundDomainConfig {
            domain: GroundDomain2DConfig::new(125.419_104, 45.72, 2.1336, 1.5, 0.05, 10.0),
            initialization: GroundDomainInitialization::ApproximateHarmonic(HarmonicWeather {
                mean_ground_temp_c: 10.0,
                amplitude_c: 0.0,
                phase_day: 35.0,
                day_of_year: 1.0,
            }),
            floor_surface_resistance_m2_k_w: 0.17,
            wall_surface_resistance_m2_k_w: 0.13,
            local_wind_factor: 1.0,
        }],
        ground_interfaces: vec![
            GroundInterface {
                driver: floor_driver,
                state_index: 0,
                conductance_w_k: floor_g,
                reconstruction: None,
            },
            GroundInterface {
                driver: wall_driver,
                state_index: 0,
                conductance_w_k: wall_g,
                reconstruction: None,
            },
        ],
        ..ThermalSolverConfig::new(ZONE)
    };

    let kiva_solver = ThermalSolver::new(kiva_model, kiva_wiring, kiva_config, DT_S, &env, 20.0)
        .expect("kiva solver");
    let legacy_solver =
        ThermalSolver::new(legacy_model, legacy_wiring, legacy_config, DT_S, &env, 20.0)
            .expect("legacy solver");
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    (kiva_solver, legacy_solver, env, ports)
}

#[test]
fn clone_shares_immutable_ground_system_tables() {
    let (mut kiva_solver, mut legacy_solver, env, ports) = paired_basement_solvers(false);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    for solver in [&mut kiva_solver, &mut legacy_solver] {
        solver.prepare_inputs(&ports, &env).expect("warmup prepare");
        solver
            .integrate(&ports, &env, &mut out)
            .expect("warmup integrate");
    }

    let legacy_before = thread_allocations().expect("the test installs the counting allocator");
    let legacy_clone = legacy_solver.clone();
    let legacy_after = thread_allocations().expect("the test installs the counting allocator");
    std::hint::black_box(&legacy_clone);
    let legacy_allocs = legacy_after - legacy_before;
    assert!(
        legacy_allocs <= 104,
        "cloning a solver without Kiva ground domains allocated {legacy_allocs} times; \
         the 104-allocation budget excludes unused above-threshold validation scratch"
    );

    let kiva_before = thread_allocations().expect("the test installs the counting allocator");
    let mut kiva_clone = kiva_solver.clone();
    let kiva_after = thread_allocations().expect("the test installs the counting allocator");
    let kiva_allocs = kiva_after - kiva_before;
    let kiva_delta = kiva_allocs.saturating_sub(legacy_allocs);

    // Mutate the cloned solver under perturbed sensible gain; the original
    // solver and its ground domain must stay bit-identical.
    let original_snapshot = kiva_solver.snapshot_state();
    let original_domain_state = kiva_solver
        .ground_domain(0)
        .expect("domain 0")
        .export_state();
    let mut perturbed_ports = ports.clone();
    perturbed_ports.thermal[0].sensible_gain_w = 5_000.0;
    for _ in 0..3 {
        kiva_clone
            .prepare_inputs(&perturbed_ports, &env)
            .expect("clone prepare");
        kiva_clone
            .integrate(&perturbed_ports, &env, &mut out)
            .expect("clone integrate");
    }
    assert_ne!(
        kiva_clone
            .ground_domain(0)
            .expect("clone domain 0")
            .export_state(),
        original_domain_state,
        "precondition: stepping the clone with perturbed gains updates its ground state"
    );
    assert_eq!(
        kiva_solver.snapshot_state(),
        original_snapshot,
        "mutating the clone must leave the original solver snapshot bit-identical"
    );
    assert_eq!(
        kiva_solver
            .ground_domain(0)
            .expect("domain 0")
            .export_state(),
        original_domain_state,
        "mutating the clone must leave the original ground domain bit-identical"
    );

    // Restoring the clone from the original snapshot and advancing both under
    // identical inputs must produce bit-identical state and outcomes.
    kiva_clone
        .restore_state(&original_snapshot)
        .expect("restore clone to original snapshot");
    for _ in 0..3 {
        kiva_solver
            .prepare_inputs(&ports, &env)
            .expect("original prepare");
        kiva_solver
            .integrate(&ports, &env, &mut out)
            .expect("original integrate");
        kiva_clone
            .prepare_inputs(&ports, &env)
            .expect("restored clone prepare");
        kiva_clone
            .integrate(&ports, &env, &mut out)
            .expect("restored clone integrate");
    }
    assert_eq!(
        kiva_clone.zone_temperatures_c(),
        kiva_solver.zone_temperatures_c(),
        "restored clone zone temperatures must match original bit-for-bit"
    );
    assert_eq!(
        kiva_clone
            .ground_domain(0)
            .expect("clone domain 0")
            .export_state(),
        kiva_solver
            .ground_domain(0)
            .expect("original domain 0")
            .export_state(),
        "restored clone ground state must match original bit-for-bit"
    );
    assert_eq!(
        kiva_clone
            .last_ground_domain_outcome(0)
            .expect("clone outcome")
            .net_boundary_energy_j
            .to_bits(),
        kiva_solver
            .last_ground_domain_outcome(0)
            .expect("original outcome")
            .net_boundary_energy_j
            .to_bits(),
        "restored clone ground step outcome must match original bit-for-bit"
    );
    assert_eq!(
        kiva_clone.snapshot_state(),
        kiva_solver.snapshot_state(),
        "restored clone full snapshot must match original bit-for-bit"
    );

    // Expected Kiva-only clone overhead for a 2-face basement domain once
    // Geometry and immutable GroundSystem tables are Arc-shared:
    // 2 config Vecs + 1 kiva_temperatures_buf + 22 GroundSystem mutable-state
    // allocations (1 domains Vec + 14 domain state + 7 runtime buffers) = 25,
    // offset by the legacy solver's 1 ground-cache Vec = 24.
    assert!(
        kiva_delta <= 25,
        "cloning a Kiva-coupled ThermalSolver added {kiva_delta} allocations over an identical \
         non-Kiva solver (kiva={kiva_allocs}, legacy={legacy_allocs}); expected <= 25 once \
         GroundDomain2D geometry and immutable GroundSystem tables are shared via Arc"
    );
}

#[test]
fn validate_snapshot_success_allocates_nothing() {
    let (mut solver, _legacy, env, ports) = paired_basement_solvers(true);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    solver.prepare_inputs(&ports, &env).expect("prepare");
    solver.integrate(&ports, &env, &mut out).expect("integrate");
    let snap = solver.snapshot_state();

    assert_eq!(
        snap.ground_domains.len(),
        1,
        "precondition: snapshot carries a 2-face Kiva ground domain"
    );
    assert_eq!(
        snap.interior_surface_temps.len(),
        1,
        "precondition: snapshot carries nested interior surface temperatures"
    );
    assert_eq!(
        snap.interior_surface_prev_temps.len(),
        1,
        "precondition: snapshot carries nested previous interior surface temperatures"
    );
    assert_eq!(
        snap.last_coupling.len(),
        1,
        "precondition: snapshot exercises scalar Woodbury validation"
    );

    // Confirm exact error messages are preserved on invalid snapshots.
    let mut bad_outer = snap.clone();
    bad_outer.interior_surface_temps.clear();
    let err = solver
        .validate_snapshot(&bad_outer)
        .expect_err("outer length mismatch must fail");
    assert_eq!(
        err.to_string(),
        "invalid thermal snapshot: interior_surface_temps length: got 0, expected 1"
    );

    let mut bad_inner_len = snap.clone();
    bad_inner_len.interior_surface_temps[0].pop();
    let err = solver
        .validate_snapshot(&bad_inner_len)
        .expect_err("inner length mismatch must fail");
    assert_eq!(
        err.to_string(),
        "invalid thermal snapshot: interior_surface_temps[0] length: got 1, expected 2"
    );

    let mut bad_non_finite = snap.clone();
    bad_non_finite.interior_surface_temps[0][1] = f64::NAN;
    let err = solver
        .validate_snapshot(&bad_non_finite)
        .expect_err("non-finite nested entry must fail");
    assert_eq!(
        err.to_string(),
        "invalid thermal snapshot: non-finite interior_surface_temps[0][1]: NaN"
    );

    let mut bad_faces = snap.clone();
    bad_faces.ground_domains[0].faces.pop();
    let err = solver
        .validate_snapshot(&bad_faces)
        .expect_err("ground face-map mismatch must fail");
    assert_eq!(
        err.to_string(),
        "invalid thermal snapshot: ground_domains[0]: faces [Floor] do not match this domain's \
         construction face map [Floor, Wall]"
    );

    let before = thread_allocations().expect("the test installs the counting allocator");
    solver
        .validate_snapshot(&snap)
        .expect("valid snapshot must pass");
    let after = thread_allocations().expect("the test installs the counting allocator");
    let allocs = after - before;
    assert_eq!(
        allocs, 0,
        "validate_snapshot allocated {allocs} times on the success path; expected 0"
    );
}

/// Committing a staged restore installs every persisted field, the Kiva ground
/// state, and the replacement scratch containers with zero heap allocations.
#[test]
fn commit_restore_allocates_nothing_for_legacy_and_kiva_solvers() {
    let (mut kiva_source, mut legacy_source, env, ports) = paired_basement_solvers(false);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    for solver in [&mut kiva_source, &mut legacy_source] {
        solver.prepare_inputs(&ports, &env).expect("prepare");
        solver.integrate(&ports, &env, &mut out).expect("integrate");
    }
    let kiva_snapshot = kiva_source.snapshot_state();
    let legacy_snapshot = legacy_source.snapshot_state();
    let (mut kiva_target, mut legacy_target, _, _) = paired_basement_solvers(false);
    assert_ne!(
        kiva_target.snapshot_state(),
        kiva_snapshot,
        "precondition: the target state differs from the source snapshot"
    );

    let kiva_prepared = kiva_target
        .prepare_restore(&kiva_snapshot)
        .expect("kiva restore prepares");
    let legacy_prepared = legacy_target
        .prepare_restore(&legacy_snapshot)
        .expect("legacy restore prepares");
    assert!(!kiva_prepared.zone_temperatures_c().is_empty());

    let before = thread_allocations().expect("the test installs the counting allocator");
    kiva_target.commit_restore(kiva_prepared);
    legacy_target.commit_restore(legacy_prepared);
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "commit_restore allocated {} times across Kiva and legacy solvers",
        after - before
    );
    assert_eq!(kiva_target.snapshot_state(), kiva_snapshot);
    assert_eq!(legacy_target.snapshot_state(), legacy_snapshot);
    assert_eq!(
        kiva_target
            .ground_domain(0)
            .expect("kiva target domain")
            .export_state(),
        kiva_source
            .ground_domain(0)
            .expect("kiva source domain")
            .export_state()
    );
}
