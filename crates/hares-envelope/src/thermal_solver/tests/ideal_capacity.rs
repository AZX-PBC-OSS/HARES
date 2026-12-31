//! Directed scalar ideal-capacity classification and the joint all-inactive
//! shortcut tests.
//!
//! These live in a test submodule because the work counters are compiled only
//! for unit tests (`cfg(test)`) and the `profiling` feature.

use super::*;
use crate::{
    InteriorExchangeConfig, InteriorRadiationEnclosure, InteriorRadiationSurface,
    WindowInteriorConvectionSurface,
};
use hares_types::THERMAL;

fn prepared_single_zone(
    env: &EnvironmentState,
    ports: &PortSlots,
    mut solver: ThermalSolver,
) -> ThermalSolver {
    solver.prepare_inputs(ports, env).unwrap();
    solver
}

fn empty_single_zone_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..Default::default()
    }
}

#[test]
fn directed_scalar_skips_non_delivering_roots_and_matches_legacy_delivering_roots() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let mut reference = solver.clone();
    let zone = ZoneId(1);

    // The uncontrolled next zone temperature is just below 20 C, so a
    // heating bound of 19 C needs no heating and a cooling bound of 21 C
    // needs no cooling.
    let heating_skipped = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(19.0));
    assert_eq!(heating_skipped, 0.0);
    assert_eq!(solver.ideal_capacity_counters().roots_skipped, 1);
    assert_eq!(solver.ideal_capacity_counters().roots_solved, 0);
    assert_eq!(solver.ideal_capacity_counters().free_float_projections, 1);
    assert_eq!(solver.ideal_capacity_counters().floor_folds, 0);

    let cooling_skipped = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(21.0));
    assert_eq!(cooling_skipped, 0.0);

    let expected_heating = reference.solve_ideal_capacity_for_target(zone, 21.0);
    let heating = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(21.0));
    assert!(heating > 0.0);
    assert_eq!(
        heating.to_bits(),
        expected_heating.to_bits(),
        "a delivering heating root must match the full scalar root bitwise"
    );

    let expected_cooling = reference.solve_ideal_capacity_for_target(zone, 19.0);
    let cooling = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(19.0));
    assert!(cooling < 0.0);
    assert_eq!(
        cooling.to_bits(),
        expected_cooling.to_bits(),
        "a delivering cooling root must match the full scalar root bitwise"
    );

    let counters = solver.ideal_capacity_counters();
    assert_eq!(
        counters.free_float_projections, 1,
        "all four calls share one prepared projection on the same zone"
    );
    assert_eq!(counters.roots_skipped, 2);
    assert_eq!(counters.roots_solved, 2);
}

#[test]
fn directed_band_skips_both_roots_in_band_and_matches_legacy_outside_the_band() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let mut reference = solver.clone();
    let zone = ZoneId(1);

    let in_band = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Band {
            heating_c: 19.0,
            cooling_c: 21.0,
        },
    );
    assert_eq!(in_band, 0.0);
    let counters = solver.ideal_capacity_counters();
    assert_eq!(counters.roots_skipped, 2);
    assert_eq!(counters.roots_solved, 0);
    assert_eq!(counters.floor_folds, 0);

    let expected_heating = reference.solve_ideal_capacity_for_target(zone, 21.0);
    let heated = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Band {
            heating_c: 21.0,
            cooling_c: 25.0,
        },
    );
    assert!(heated > 0.0);
    assert_eq!(heated.to_bits(), expected_heating.to_bits());

    let expected_cooling = reference.solve_ideal_capacity_for_target(zone, 19.0);
    let cooled = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Band {
            heating_c: 15.0,
            cooling_c: 19.0,
        },
    );
    assert!(cooled < 0.0);
    assert_eq!(cooled.to_bits(), expected_cooling.to_bits());
}

#[test]
fn directed_skip_clears_failure_state_and_leaves_step_degraded_set_untouched() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let zone = ZoneId(1);
    solver.ideal_capacity_failure_counts.insert(zone, 2);
    solver.ideal_capacity_warned_zones.insert(zone);
    solver.ideal_capacity_degraded_warned_zones.insert(zone);
    solver.ideal_capacity_degraded_zones.insert(zone);
    solver.last_good_capacity_w.insert(zone, 500.0);

    let skipped = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(21.0));
    assert_eq!(skipped, 0.0);
    assert_eq!(solver.last_good_capacity_w.get(&zone), Some(&0.0));
    assert!(!solver.ideal_capacity_failure_counts.contains_key(&zone));
    assert!(!solver.ideal_capacity_warned_zones.contains(&zone));
    assert!(!solver.ideal_capacity_degraded_warned_zones.contains(&zone));
    assert!(
        solver.ideal_capacity_degraded_zones.contains(&zone),
        "the step-scoped degraded set belongs to prepare_inputs, not the solve"
    );
}

#[test]
fn directed_fallback_matches_the_legacy_root_once_for_non_finite_and_malformed_band() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let mut reference = solver.clone();
    let zone = ZoneId(1);
    for target in [&mut solver, &mut reference] {
        target.ideal_capacity_failure_counts.insert(zone, 1);
        target.ideal_capacity_warned_zones.insert(zone);
        target.last_good_capacity_w.insert(zone, 250.0);
    }
    let expected = reference.solve_ideal_capacity_for_target(zone, f64::NAN);
    let actual = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Heating(f64::NAN),
    );
    assert_eq!(actual.to_bits(), expected.to_bits());
    assert_eq!(
        solver.ideal_capacity_failure_counts.get(&zone),
        reference.ideal_capacity_failure_counts.get(&zone),
        "the fallback must record one failure, not double-count it"
    );
    assert_eq!(
        solver.ideal_capacity_warned_zones.contains(&zone),
        reference.ideal_capacity_warned_zones.contains(&zone)
    );
    assert_eq!(
        solver.last_good_capacity_w.get(&zone),
        reference.last_good_capacity_w.get(&zone)
    );
    assert_eq!(solver.ideal_capacity_counters().roots_skipped, 0);

    let mut band_solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let mut band_reference = band_solver.clone();
    let expected_q_heat = band_reference.solve_ideal_capacity_for_target(zone, 22.0);
    let expected_band = if expected_q_heat > 0.0 {
        expected_q_heat
    } else {
        let q_cool = band_reference.solve_ideal_capacity_for_target(zone, 20.0);
        if q_cool < 0.0 { q_cool } else { 0.0 }
    };
    let actual_band = band_solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Band {
            heating_c: 22.0,
            cooling_c: 20.0,
        },
    );
    assert_eq!(
        actual_band.to_bits(),
        expected_band.to_bits(),
        "a malformed band must keep the legacy two-call scalar resolution"
    );
    assert_eq!(band_solver.ideal_capacity_counters().roots_skipped, 0);
}

#[test]
fn directed_zero_gain_fallback_preserves_legacy_failure_accounting() {
    let env = env_for_temp(20.0, 10.0);
    let model = StateSpaceModel::from_discrete(
        DMatrix::from_row_slice(1, 1, &[0.5]),
        DMatrix::from_row_slice(1, 2, &[0.003, 0.0]),
        DMatrix::from_row_slice(1, 1, &[1.0]),
        DMatrix::zeros(1, 2),
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
        zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
        zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
        outdoor_temp_input_indices: vec![0],
        ..StateSpaceWiring::default()
    };
    let mut solver = ThermalSolver::new(
        model,
        wiring,
        ThermalSolverConfig::new(ZoneId(1)),
        60.0,
        &env,
        20.0,
    )
    .unwrap();
    let ports = empty_single_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let mut reference = solver.clone();
    let zone = ZoneId(1);
    for target in [&mut solver, &mut reference] {
        target.ideal_capacity_failure_counts.insert(zone, 2);
        target.last_good_capacity_w.insert(zone, 250.0);
    }

    let expected = reference.solve_ideal_capacity_for_target(zone, 21.0);
    let actual = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(21.0));

    assert_eq!(actual.to_bits(), expected.to_bits());
    assert_eq!(actual, 250.0, "the degraded fallback returns last-good");
    assert_eq!(
        solver.ideal_capacity_failure_counts.get(&zone),
        reference.ideal_capacity_failure_counts.get(&zone)
    );
    assert_eq!(
        solver.ideal_capacity_warned_zones.contains(&zone),
        reference.ideal_capacity_warned_zones.contains(&zone)
    );
    assert_eq!(
        solver.zone_capacity_degraded(zone),
        reference.zone_capacity_degraded(zone)
    );
    assert_eq!(solver.ideal_capacity_counters().roots_skipped, 0);
    assert_eq!(
        solver.ideal_capacity_counters().roots_solved,
        0,
        "a failed root must not be counted as solved"
    );
}

#[test]
fn directed_projection_cache_misses_after_refresh_and_coupling_invalidation() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = prepared_single_zone(&env, &ports, one_zone_solver(&env));
    let zone = ZoneId(1);
    let _ = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(21.0));
    let _ = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(22.0));
    assert_eq!(solver.ideal_capacity_counters().free_float_projections, 1);

    let mut changed_ports = ports.clone();
    changed_ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);
    assert!(
        solver
            .refresh_prepared_port_inputs(&changed_ports, &env)
            .unwrap()
    );
    let mut reference = solver.clone();
    let expected = reference.solve_ideal_capacity_for_target(zone, 21.0);
    let refreshed = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(21.0));
    assert_eq!(
        refreshed.to_bits(),
        expected.to_bits(),
        "a refreshed background must recompute the projection bitwise"
    );
    assert_eq!(
        solver.ideal_capacity_counters().free_float_projections,
        2,
        "the prefix generation bump after refresh must invalidate the free-tail projection"
    );
    solver.prepare_inputs(&ports, &env).unwrap();
    let _ = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(21.0));
    assert_eq!(
        solver.ideal_capacity_counters().free_float_projections,
        3,
        "a new prepared step must invalidate the free-tail projection"
    );

    let coupled_env = env_for_temp(20.0, 10.0);
    let mut coupled = prepared_single_zone(
        &coupled_env,
        &ports,
        solver_with_infiltration(&coupled_env, InfiltrationMethod::Ach { ach: 0.5 }),
    );
    assert!(!coupled.last_coupling.is_empty());
    let mut reference = coupled.clone();
    let expected = reference.solve_ideal_capacity_for_target(zone, 18.0);
    assert!(
        expected < 0.0,
        "the coupled fixture must deliver cooling at 18 C: {expected}"
    );
    let counters_before = coupled.ideal_capacity_counters();
    let first = coupled
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(18.0));
    assert_eq!(
        first.to_bits(),
        expected.to_bits(),
        "a delivering coupled cooling root must match the full scalar root bitwise"
    );
    let counters_after_first = coupled.ideal_capacity_counters();
    assert_eq!(
        counters_after_first.roots_solved,
        counters_before.roots_solved + 1,
        "a delivering directed root must count one solved root"
    );
    assert_eq!(
        counters_after_first.roots_skipped, 0,
        "a delivering directed root must not count as skipped"
    );
    let first_projections = coupled.ideal_capacity_counters().free_float_projections;
    let again = coupled
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(18.0));
    assert_eq!(again.to_bits(), expected.to_bits());
    assert_eq!(
        coupled.ideal_capacity_counters().free_float_projections,
        first_projections,
        "an unchanged coupled step reuses the projection"
    );
    coupled.invalidate_woodbury_factorization();
    let after = coupled
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Cooling(18.0));
    assert_eq!(after.to_bits(), expected.to_bits());
    assert_eq!(
        coupled.ideal_capacity_counters().free_float_projections,
        first_projections + 1,
        "coupling invalidation must drop the projection"
    );
}

#[test]
fn directed_projection_recomputes_after_active_model_switch() {
    let rates = [0.1, 0.2];
    let mut env = env_for_temp(20.0, 10.0);
    env.domains.schedule.payload_mut().push(rates[0]);
    let ports = empty_single_zone_ports();
    let mut solver = flow_variant_solver(&env, &rates);
    let zone = ZoneId(1);
    solver.prepare_inputs(&ports, &env).unwrap();
    assert_eq!(solver.active_flow_model, Some(0));
    let _ = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(22.0));
    assert_eq!(solver.ideal_capacity_counters().free_float_projections, 1);

    env.domains.schedule.payload_mut()[0] = rates[1];
    solver.prepare_inputs(&ports, &env).unwrap();
    assert_eq!(solver.active_flow_model, Some(1));
    let mut reference = solver.clone();
    let expected = reference.solve_ideal_capacity_for_target(zone, 22.0);
    let actual = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(22.0));

    assert!(actual > 0.0);
    assert_eq!(actual.to_bits(), expected.to_bits());
    assert_eq!(solver.ideal_capacity_counters().free_float_projections, 2);
}

#[test]
fn directed_interior_convection_folds_two_sided_targets() {
    let env = env_for_temp(24.0, 24.0);
    let ports = empty_single_zone_ports();
    let config = ThermalSolverConfig {
        interior_convection_surfaces: vec![discrete_floor_surface()],
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver = ThermalSolver::new(
        discrete_floor_model(),
        discrete_floor_wiring(),
        config,
        60.0,
        &env,
        24.0,
    )
    .unwrap();
    solver.x = DVector::from_vec(vec![24.0, 20.0]);
    solver.prepare_inputs(&ports, &env).unwrap();
    let zone = ZoneId(1);
    let mut reference = solver.clone();

    // The pre-fold next zone temperature is 12 C; cooling to 12.01 C has a
    // non-negative pre-fold HVAC share, yet the upward floor transfer can
    // turn it into cooling delivery, so the gate must solve the full root.
    let target = 12.01;
    let expected = reference.solve_ideal_capacity_for_target(zone, target);
    assert!(
        expected < 0.0,
        "the fixture must fold into cooling delivery: {expected}"
    );
    let directed = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Cooling(target),
    );
    assert_eq!(
        directed.to_bits(),
        expected.to_bits(),
        "with floor buoyancy the cooling root must match the full root bitwise"
    );
    let counters = solver.ideal_capacity_counters();
    assert_eq!(counters.roots_skipped, 0);
    assert_eq!(counters.roots_solved, 1);
    assert_eq!(counters.floor_folds, 1);

    // Interior convection is two-sided, so a heating bound below the
    // pre-fold free-float temperature still resolves the full root through
    // the fold instead of being skipped as a monotone floor fold would be.
    let skipped = solver
        .solve_ideal_capacity_for_target_directed(zone, crate::IdealCapacityTarget::Heating(11.0));
    assert_eq!(skipped, 0.0);
    let counters = solver.ideal_capacity_counters();
    assert_eq!(counters.roots_skipped, 0);
    assert_eq!(counters.roots_solved, 2);
    assert_eq!(counters.floor_folds, 2);

    // An in-band pair with interior convection folds both roots and matches
    // the legacy band selection bitwise.
    let before = solver.ideal_capacity_counters();
    let mut band_reference = solver.clone();
    let expected_band = band_reference.solve_ideal_capacity_for_target(zone, target);
    let band = solver.solve_ideal_capacity_for_target_directed(
        zone,
        crate::IdealCapacityTarget::Band {
            heating_c: 11.0,
            cooling_c: target,
        },
    );
    assert!(band < 0.0);
    assert_eq!(band.to_bits(), expected_band.to_bits());
    let after = solver.ideal_capacity_counters();
    assert_eq!(after.roots_skipped, before.roots_skipped);
    assert_eq!(after.roots_solved, before.roots_solved + 2);
    assert_eq!(after.floor_folds, before.floor_folds + 2);
}

fn two_zone_shortcut_solver(env: &EnvironmentState) -> ThermalSolver {
    let model = StateSpaceModel::from_discrete(
        DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
        DMatrix::from_row_slice(2, 3, &[0.0, 0.003, 0.0, 0.0, 0.0, 0.003]),
        DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]),
        DMatrix::zeros(2, 3),
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
        zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
        zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
        ..StateSpaceWiring::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        multi_zone: true,
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver = ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap();
    solver.x = DVector::from_vec(vec![20.0, 20.0]);
    solver
}

fn two_zone_ports() -> PortSlots {
    PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        ..Default::default()
    }
}

#[test]
fn joint_all_inactive_band_and_one_sided_targets_return_zero_without_sensitivity_work() {
    let env = env_for_temp(20.0, 10.0);
    let ports = two_zone_ports();
    let mut solver = two_zone_shortcut_solver(&env);
    solver.prepare_inputs(&ports, &env).unwrap();
    solver.ideal_capacity_failure_counts.insert(ZoneId(1), 2);
    solver.last_good_capacity_w.insert(ZoneId(1), 500.0);
    let requests = [
        crate::IdealCapacityRequest::heating(ZoneId(1), 5.0),
        crate::IdealCapacityRequest::band(ZoneId(2), 5.0, 25.0),
    ];
    let mut caps = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut caps)
        .unwrap();
    assert_eq!(caps, vec![(ZoneId(1), 0.0), (ZoneId(2), 0.0)]);
    let counters = solver.ideal_capacity_counters();
    assert_eq!(counters.joint_early_returns, 1);
    assert_eq!(counters.joint_sensitivity_responses, 0);
    assert_eq!(solver.last_good_capacity_w.get(&ZoneId(1)), Some(&0.0));
    assert!(
        !solver
            .ideal_capacity_failure_counts
            .contains_key(&ZoneId(1))
    );
}

#[test]
fn joint_mixed_active_and_inactive_requests_run_the_full_sensitivity_solve() {
    let env = env_for_temp(20.0, 10.0);
    let ports = two_zone_ports();
    let mut solver = two_zone_shortcut_solver(&env);
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        crate::IdealCapacityRequest::heating(ZoneId(1), 25.0),
        crate::IdealCapacityRequest::heating(ZoneId(2), 5.0),
    ];
    let mut caps = Vec::new();

    solver
        .solve_ideal_capacities_for_targets(&requests, &mut caps)
        .unwrap();

    assert_eq!(caps.len(), 2);
    assert!(caps[0].1 > 0.0, "the below-bound zone needs heating");
    assert_eq!(caps[1], (ZoneId(2), 0.0));
    let counters = solver.ideal_capacity_counters();
    assert_eq!(counters.joint_early_returns, 0);
    assert_eq!(counters.joint_sensitivity_responses, 2);
}

fn window_exchange_config(
    multi_zone: bool,
    zone_input_col: usize,
    surface_input_col: usize,
) -> ThermalSolverConfig {
    ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        multi_zone,
        interior_exchange: InteriorExchangeConfig {
            radiation_surfaces: vec![InteriorRadiationSurface {
                input_col: surface_input_col,
                area_m2: 10.0,
                emissivity: 0.9,
                r_th_k_w: 0.01,
                temp_from_state: vec![(0, 2.0)],
                temp_from_ext: Vec::new(),
                cross_surface_inputs: Vec::new(),
            }],
            radiation_enclosures: vec![InteriorRadiationEnclosure {
                surface_start: 0,
                surface_len: 1,
            }],
            window_surfaces: vec![WindowInteriorConvectionSurface {
                zone_id: ZoneId(1),
                zone_state_row: 0,
                zone_input_col,
                surface_input_col,
                radiation_surface_index: 0,
                diagnostic_index: None,
                area_m2: 10.0,
                tilt_deg: 90.0,
                height_m: 1.2,
                h_static_w_m2_k: 0.1,
            }],
        },
        ..ThermalSolverConfig::new(ZoneId(1))
    }
}

fn single_zone_window_exchange_solver(env: &EnvironmentState) -> ThermalSolver {
    let model = StateSpaceModel::from_discrete(
        DMatrix::from_row_slice(1, 1, &[0.5]),
        DMatrix::from_row_slice(1, 2, &[0.003, 0.0]),
        DMatrix::from_row_slice(1, 1, &[1.0]),
        DMatrix::zeros(1, 2),
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
        zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
        zone_sensible_input_indices: HashMap::from([(ZoneId(1), 0)]),
        ..StateSpaceWiring::default()
    };
    let mut solver = ThermalSolver::new(
        model,
        wiring,
        window_exchange_config(false, 0, 1),
        60.0,
        env,
        20.0,
    )
    .unwrap();
    solver.x = DVector::from_vec(vec![20.0]);
    solver
}

fn two_zone_window_exchange_solver(env: &EnvironmentState) -> ThermalSolver {
    let model = StateSpaceModel::from_discrete(
        DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
        DMatrix::from_row_slice(2, 4, &[0.0, 0.003, 0.0, 0.0, 0.0, 0.0, 0.003, 0.0]),
        DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]),
        DMatrix::zeros(2, 4),
    )
    .unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
        zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
        zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
        ..StateSpaceWiring::default()
    };
    let mut solver = ThermalSolver::new(
        model,
        wiring,
        window_exchange_config(true, 1, 3),
        60.0,
        env,
        20.0,
    )
    .unwrap();
    solver.x = DVector::from_vec(vec![20.0, 20.0]);
    solver
}

#[test]
fn joint_inactive_shortcut_accounts_for_dynamic_window_exchange() {
    let env = env_for_temp(20.0, 10.0);
    let mut ports = two_zone_ports();
    let mut solver = two_zone_window_exchange_solver(&env);
    solver.prepare_inputs(&ports, &env).unwrap();

    // The linearized free response is 10 C, inside this band. The warmer
    // glass transfers heat into the zone and takes the exact response above
    // its cooling bound, so the all-inactive shortcut must not return zero.
    let requests = [crate::IdealCapacityRequest::band(ZoneId(1), 9.5, 10.5)];
    let mut caps = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut caps)
        .unwrap();
    assert_eq!(caps.len(), 1);
    assert!(
        caps[0].1 < 0.0,
        "the exact window exchange requires cooling, got {:?}",
        caps[0]
    );

    ports.thermal[0].add(caps[0].1, 0.0, 0.0, ThermalCategory::HvacCooling);
    let mut update = DomainUpdate::empty(THERMAL);
    solver.integrate(&ports, &env, &mut update).unwrap();
    let actual_c = update
        .zone_temperatures_c
        .iter()
        .find(|(zone, _)| *zone == ZoneId(1))
        .map(|(_, temp)| *temp)
        .unwrap();
    assert!(
        (actual_c - 10.5).abs() < 2e-9,
        "the joint exact solve must land on the cooling bound, got {actual_c} C"
    );
}

#[test]
fn directed_band_accounts_for_dynamic_window_exchange() {
    let env = env_for_temp(20.0, 10.0);
    let ports = empty_single_zone_ports();
    let mut solver = single_zone_window_exchange_solver(&env);
    solver.prepare_inputs(&ports, &env).unwrap();
    let mut reference = solver.clone();
    let expected = reference.solve_ideal_capacity_for_target(ZoneId(1), 10.5);
    assert!(
        expected < 0.0,
        "the full exact solve must require cooling, got {expected}"
    );

    let actual = solver.solve_ideal_capacity_for_target_directed(
        ZoneId(1),
        crate::IdealCapacityTarget::Band {
            heating_c: 9.5,
            cooling_c: 10.5,
        },
    );
    assert_eq!(
        actual.to_bits(),
        expected.to_bits(),
        "the directed band must not skip the exact window-cooling root"
    );
}

#[test]
fn joint_shortcut_falls_through_for_fixed_nonzero_neutral_and_interior_convection() {
    let env = env_for_temp(20.0, 10.0);
    let empty_ports = two_zone_ports();

    // Fixed targets always run the full joint body even when the base
    // state is at the target.
    let mut fixed = two_zone_shortcut_solver(&env);
    fixed.prepare_inputs(&empty_ports, &env).unwrap();
    let mut caps = Vec::new();
    fixed
        .solve_ideal_capacities_for_targets(
            &[crate::IdealCapacityRequest::fixed(ZoneId(1), 10.0)],
            &mut caps,
        )
        .unwrap();
    assert_eq!(fixed.ideal_capacity_counters().joint_early_returns, 0);
    assert_eq!(
        fixed.ideal_capacity_counters().joint_sensitivity_responses,
        1
    );

    // A nonzero neutral buffer must run the full joint body.
    let mut gained_ports = two_zone_ports();
    gained_ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);
    let mut gained = two_zone_shortcut_solver(&env);
    gained.prepare_inputs(&gained_ports, &env).unwrap();
    gained
        .solve_ideal_capacities_for_targets(
            &[crate::IdealCapacityRequest::heating(ZoneId(1), 5.0)],
            &mut caps,
        )
        .unwrap();
    assert_eq!(gained.ideal_capacity_counters().joint_early_returns, 0);
    assert_eq!(
        gained.ideal_capacity_counters().joint_sensitivity_responses,
        1
    );

    // A configured floor-buoyancy surface must run the full joint body.
    let floor_config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        multi_zone: true,
        interior_convection_surfaces: vec![discrete_floor_surface()],
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut floor_solver = ThermalSolver::new(
        discrete_floor_model(),
        discrete_floor_wiring(),
        floor_config,
        60.0,
        &env,
        24.0,
    )
    .unwrap();
    floor_solver.x = DVector::from_vec(vec![24.0, 20.0]);
    floor_solver
        .prepare_inputs(&empty_single_zone_ports(), &env)
        .unwrap();
    floor_solver
        .solve_ideal_capacities_for_targets(
            &[crate::IdealCapacityRequest::cooling(ZoneId(1), 25.0)],
            &mut caps,
        )
        .unwrap();
    assert_eq!(
        floor_solver.ideal_capacity_counters().joint_early_returns,
        0
    );
    assert_eq!(
        floor_solver
            .ideal_capacity_counters()
            .joint_sensitivity_responses,
        1
    );
}
