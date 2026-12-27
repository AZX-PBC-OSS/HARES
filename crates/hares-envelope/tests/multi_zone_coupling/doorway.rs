//! Doorway mixing and simultaneous multi-zone ideal-HVAC tests.

use super::*;

// ---------------------------------------------------------------------------
// Multi-zone doorway mixing fixtures and behavioural tests
// ---------------------------------------------------------------------------

fn zone_chain_env(n: usize, temps: &[f64], dt_s: f64, humidity_ratios: &[f64]) -> EnvironmentState {
    let mut env = two_zone_env(temps[0], temps[1], 10.0);
    env.zones = (0..n)
        .map(|i| ZoneState {
            id: ZoneId(i as u16 + 1),
            temperature_c: temps[i],
            humidity_ratio: humidity_ratios[i],
            volume_m3: 200.0 + 20.0 * (i % 3) as f64,
        })
        .collect();
    env.time_res = chrono::Duration::milliseconds((dt_s * 1000.0) as i64);
    env
}

fn chain_doorways(n: usize) -> Vec<DoorwayConfig> {
    (0..n.saturating_sub(1))
        .map(|i| {
            DoorwayConfig::new(
                format!("door_{i}_{}", i + 1),
                ZoneId(i as u16 + 1),
                ZoneId(i as u16 + 2),
                1.2,
                2.4,
                DoorwayOpenFraction::Constant(1.0),
            )
        })
        .collect()
}

fn n_zone_doorway_solver(
    env: &EnvironmentState,
    dt_s: f64,
    capacitances: &[f64],
    ua_ext_w_k: f64,
    ventilation_ach: Option<f64>,
    doorways: Vec<DoorwayConfig>,
) -> ThermalSolver {
    let n = capacitances.len();
    let mut a_c = DMatrix::zeros(n, n);
    let mut b_c = DMatrix::zeros(n, n + 1);
    for (i, &c) in capacitances.iter().enumerate() {
        a_c[(i, i)] = -ua_ext_w_k / c;
        b_c[(i, 0)] = ua_ext_w_k / c;
        b_c[(i, i + 1)] = 1.0 / c;
    }
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping)
        .expect("n-zone doorway model must be stable");
    let wiring = StateSpaceWiring {
        zone_state_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_output_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_sensible_input_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i + 1)).collect(),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: (0..n)
            .map(|i| (ZoneId(i as u16 + 1), capacitances[i]))
            .collect(),
        node_capacitances: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), capacitances[i]))
            .collect(),
        node_index: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), i))
            .collect(),
        ..Default::default()
    };
    let infiltration = ventilation_ach
        .map(|ach| {
            (0..n)
                .map(|i| (ZoneId(i as u16 + 1), InfiltrationMethod::Ach { ach }))
                .collect()
        })
        .unwrap_or_default();
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        infiltration,
        doorways,
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver =
        ThermalSolver::new(model, wiring, config, dt_s, env, env.zones[0].temperature_c)
            .expect("n-zone doorway solver constructs");
    let mut snap = solver.snapshot_state();
    for (i, zone) in env.zones.iter().enumerate() {
        snap.x[i] = zone.temperature_c;
    }
    solver
        .restore_state(&snap)
        .expect("restore initial temperatures");
    solver
}

fn n_zone_ports(n: usize) -> PortSlots {
    PortSlots {
        thermal: (0..n)
            .map(|i| ThermalAccumulator::new(ZoneId(i as u16 + 1)))
            .collect(),
        ..Default::default()
    }
}

fn zone_temp_in_update(update: &DomainUpdate, zone: ZoneId) -> f64 {
    update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == zone)
        .map(|(_, t)| *t)
        .expect("zone must be in update")
}

#[test]
fn doorway_mixing_stiff_n_zone_convex_hull_and_conservation() {
    for n in [2usize, 4, 8, 12] {
        let temps: Vec<f64> = (0..n)
            .map(|i| if i % 2 == 0 { 35.0 } else { 5.0 })
            .collect();
        let humidity = vec![0.008; n];
        let dt_s = 3600.0;
        let env = zone_chain_env(n, &temps, dt_s, &humidity);
        let capacitances: Vec<f64> = (0..n).map(|i| 4_000.0 + 500.0 * (i % 3) as f64).collect();
        let mut solver =
            n_zone_doorway_solver(&env, dt_s, &capacitances, 0.0, None, chain_doorways(n));
        let ports = n_zone_ports(n);
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
            .expect("stiff doorway step");
        let mixing = solver.last_mixing();
        assert_eq!(mixing.len(), n - 1);
        for record in mixing {
            let alpha = dt_s * record.sensible_conductance_w_k / capacitances[0];
            assert!(
                alpha > 50.0,
                "fixture must be in extreme stiffness, alpha={alpha}"
            );
        }
        let final_temps: Vec<f64> = (0..n)
            .map(|i| zone_temp_in_update(&update, ZoneId(i as u16 + 1)))
            .collect();
        for &temp in &final_temps {
            assert!(
                (5.0 - 1e-9..=35.0 + 1e-9).contains(&temp),
                "n={n}: doorway mixing left the convex hull: {temp}"
            );
        }
        assert!(
            final_temps.iter().any(|&t| t > 5.0 + 1e-6)
                && final_temps.iter().any(|&t| t < 35.0 - 1e-6),
            "n={n}: connected doorway graph must mix the zones"
        );
        let stored_w: f64 = (0..n)
            .map(|i| capacitances[i] * (final_temps[i] - temps[i]) / dt_s)
            .sum();
        assert!(
            stored_w.abs() < 1e-10,
            "n={n}: adiabatic doorway step violated energy conservation: {stored_w} W"
        );
        assert!(
            solver.component_gains().zone_air_balance_residual_w.abs() < 1e-8,
            "n={n}: indoor-zone balance must include doorway heat transfer: {} W",
            solver.component_gains().zone_air_balance_residual_w
        );
        // Exact pairwise sensible conservation: each exchange record equals
        // h_mix * (T_from_next - T_to_next), and the doorway pair's signed
        // contributions cancel exactly.
        assert_eq!(update.interzone_exchanges.len(), n - 1);
        for (exchange, record) in update.interzone_exchanges.iter().zip(mixing) {
            let t_from = zone_temp_in_update(&update, exchange.from_zone);
            let t_to = zone_temp_in_update(&update, exchange.to_zone);
            let from_to = record.sensible_conductance_w_k * (t_from - t_to);
            let to_from = record.sensible_conductance_w_k * (t_to - t_from);
            assert!(
                (exchange.sensible_w - from_to).abs() < 1e-11,
                "n={n}: pairwise sensible mismatch: {} vs {}",
                exchange.sensible_w,
                from_to
            );
            assert!(
                (from_to + to_from).abs() < 1e-11,
                "n={n}: pairwise sensible conservation violated: {} W",
                from_to + to_from
            );
        }
    }
}

#[test]
fn doorway_mixing_closes_affine_balance_with_woodbury_and_infiltration() {
    for ua_ext in [0.0, 25.0] {
        let n = 4usize;
        let temps = vec![32.0, 8.0, 26.0, 12.0];
        let humidity = vec![0.008; n];
        let dt_s = 900.0;
        let env = zone_chain_env(n, &temps, dt_s, &humidity);
        let capacitances: Vec<f64> = (0..n).map(|i| 30_000.0 + 7_000.0 * i as f64).collect();
        let mut solver = n_zone_doorway_solver(
            &env,
            dt_s,
            &capacitances,
            ua_ext,
            Some(0.6),
            chain_doorways(n),
        );
        let mut ports = n_zone_ports(n);
        for (i, acc) in ports.thermal.iter_mut().enumerate() {
            let gain = [400.0, -250.0, 150.0, -80.0][i];
            acc.add(gain, 0.0, 0.0, ThermalCategory::InternalGain);
        }
        solver
            .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
            .expect("coupled doorway step");
        let (gains, stored, loss) = solver.thermal_balance_terms();
        let closure = gains.iter().sum::<f64>() - stored - loss;
        assert!(
            closure.abs() < 1e-8,
            "ua_ext={ua_ext}: affine full-system closure residual {closure} W"
        );
        assert!(
            solver.component_gains().zone_air_balance_residual_w.abs() < 1e-8,
            "ua_ext={ua_ext}: Woodbury indoor-zone balance omitted doorway flow: {} W",
            solver.component_gains().zone_air_balance_residual_w
        );
        let gains = solver.component_gains();
        assert_eq!(gains.by_zone.len(), n);
        assert!(
            gains.by_zone.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "per-zone gains must be sorted by zone id"
        );
        let interzone_sum: f64 = gains
            .by_zone
            .iter()
            .map(|(_, zone)| zone.interzone_heat_gain_w)
            .sum();
        assert!(
            interzone_sum.abs() < 1e-9,
            "per-zone interzone heat must sum to zero: {interzone_sum} W"
        );
        let hvac_sum: f64 = gains
            .by_zone
            .iter()
            .map(|(_, zone)| zone.hvac_heating_w + zone.hvac_cooling_w)
            .sum();
        assert!((hvac_sum - (gains.hvac_heating_w + gains.hvac_cooling_w)).abs() < 1e-9);
        for (zone, zone_gains) in &gains.by_zone {
            assert!(
                zone_gains.zone_air_balance_residual_w.abs() < 1e-8,
                "ua_ext={ua_ext}: zone {zone:?} balance residual {} W",
                zone_gains.zone_air_balance_residual_w
            );
        }
        let direct_stored: f64 = solver
            .state_vector()
            .iter()
            .take(n)
            .enumerate()
            .map(|(i, &t)| capacitances[i] * (t - temps[i]) / dt_s)
            .sum();
        assert!(
            (stored - direct_stored).abs() < 1e-8,
            "ua_ext={ua_ext}: stored energy mismatch {stored} vs {direct_stored}"
        );
    }
}

#[test]
fn doorway_mixing_couples_simultaneously_with_per_step_tarp_diagonal() {
    let temps = [30.0, 20.0];
    let humidity = [0.008, 0.008];
    let dt_s = 300.0;
    let env = zone_chain_env(2, &temps, dt_s, &humidity);
    let caps = [20_000.0, 20_000.0];
    let n = 2;
    let mut a_c = DMatrix::zeros(n, n);
    let mut b_c = DMatrix::zeros(n, n + 1);
    for (i, &c) in caps.iter().enumerate() {
        a_c[(i, i)] = -10.0 / c;
        b_c[(i, 0)] = 10.0 / c;
        b_c[(i, i + 1)] = 1.0 / c;
    }
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_output_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_sensible_input_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i + 1)).collect(),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: (0..n).map(|i| (ZoneId(i as u16 + 1), caps[i])).collect(),
        node_capacitances: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), caps[i]))
            .collect(),
        node_index: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), i))
            .collect(),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        film_coefficient_model: hares_envelope::FilmCoefficientModel::PerStepTarp,
        infiltration: vec![
            (ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 }),
            (ZoneId(2), InfiltrationMethod::Ach { ach: 0.5 }),
        ],
        interior_convection_injections: vec![hares_envelope::InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: 30.0,
            tilt_deg: 0.0,
            static_r_film_int_m2_k_w: 1.5,
            c_surface_j_k: caps[1],
            c_zone_j_k: caps[0],
        }],
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver = ThermalSolver::new(model, wiring, config, dt_s, &env, 30.0).unwrap();
    let mut snap = solver.snapshot_state();
    snap.x[0] = 30.0;
    snap.x[1] = 20.0;
    solver.restore_state(&snap).unwrap();
    let ports = n_zone_ports(2);
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZoneId(1),
            target_c: 24.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZoneId(2),
            target_c: 22.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    let q1 = capacities.iter().find(|(z, _)| *z == ZoneId(1)).unwrap().1;
    let q2 = capacities.iter().find(|(z, _)| *z == ZoneId(2)).unwrap().1;
    let mut delivery = n_zone_ports(2);
    delivery.thermal[0].add(
        q1,
        0.0,
        0.0,
        if q1 >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        },
    );
    delivery.thermal[1].add(
        q2,
        0.0,
        0.0,
        if q2 >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        },
    );
    let update = solver
        .resolve_new(&delivery, &env, Duration::from_secs_f64(dt_s))
        .unwrap();
    let t1 = zone_temp_in_update(&update, ZoneId(1));
    let t2 = zone_temp_in_update(&update, ZoneId(2));
    assert!((t1 - 24.0).abs() < 1e-9, "t1={t1}, q1={q1}, q2={q2}");
    assert!((t2 - 22.0).abs() < 1e-9, "t2={t2}, q1={q1}, q2={q2}");
    let (gains, stored, loss) = solver.thermal_balance_terms();
    let closure = gains.iter().sum::<f64>() - stored - loss;
    assert!(
        closure.abs() < 1e-8,
        "PerStepTarp+doorway closure {closure} W"
    );
    assert!(
        solver.component_gains().zone_air_balance_residual_w.abs() < 1e-8,
        "PerStepTarp indoor-zone balance omitted doorway flow: {} W",
        solver.component_gains().zone_air_balance_residual_w
    );
    assert!(
        solver
            .snapshot_state()
            .last_diag_coupling
            .as_ref()
            .is_some_and(|diag| !diag.is_empty()),
        "fixture must activate the PerStepTarp diagonal correction"
    );
}

#[test]
fn conductively_coupled_zones_hit_distinct_targets_in_one_simultaneous_solve() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 20.0;
    snap.x[1] = 26.0;
    solver.restore_state(&snap).unwrap();
    let mut ports = two_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    for (zone, capacity) in capacities {
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone)
            .unwrap();
        let category = if capacity >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        acc.add(capacity, 0.0, 0.0, category);
    }
    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();
    let t1 = zone_temp_in_update(&update, ZONE1);
    let t2 = zone_temp_in_update(&update, ZONE2);
    assert!((t1 - 22.0).abs() < 1e-9, "t1={t1}");
    assert!((t2 - 24.0).abs() < 1e-9, "t2={t2}");
}

#[test]
fn conflicting_same_zone_ideal_targets_fail_closed_and_dedup_identical_targets() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let ports = two_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let conflicting = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    let err = solver
        .solve_ideal_capacities_for_targets(&conflicting, &mut capacities)
        .expect_err("conflicting same-zone targets must fail closed");
    assert!(
        matches!(err, ThermalSolverError::ConflictingIdealCapacityTargets { zone, .. } if zone == ZONE1),
        "unexpected error: {err}"
    );
    let duplicates = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    solver
        .solve_ideal_capacities_for_targets(&duplicates, &mut capacities)
        .unwrap();
    assert_eq!(capacities.len(), 2);
    assert_eq!(capacities[0].0, ZONE1);
    assert_eq!(capacities[1].0, ZONE2);
}

#[test]
fn singular_ideal_capacity_sensitivity_fails_closed() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    // Zone 2's sensible input column stays zero, so its sensitivity column
    // is identically zero and the gain matrix is singular.
    let (model, wiring) = zero_zone2_gain_model();
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).unwrap();
    let ports = two_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    let err = solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .expect_err("a singular sensitivity matrix must fail closed");
    assert!(
        matches!(err, ThermalSolverError::IdealCapacitySolveFailed { .. }),
        "unexpected error: {err}"
    );

    let one_target = [IdealCapacityRequest {
        zone: ZONE2,
        target_c: 24.0,
        cooling_band_c: None,
    }];
    let err = solver
        .solve_ideal_capacities_for_targets(&one_target, &mut capacities)
        .expect_err("a multi-zone single-target zero gain must also fail closed");
    assert!(
        matches!(err, ThermalSolverError::IdealCapacitySolveFailed { .. }),
        "unexpected single-target error: {err}"
    );
    assert!(capacities.is_empty());
}

#[test]
fn doorway_construction_rejects_a_zone_without_sensible_injection() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let (model, wiring) = zero_zone2_gain_model();
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZONE1)
    };
    let err = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
        .expect_err("a doorway zone with no sensible injection must fail construction");
    assert!(
        err.to_string().contains("door_0_1") && err.to_string().contains("zone_b"),
        "error must name the connection and unwired side: {err}"
    );
}

#[test]
fn simultaneous_ideal_solve_nets_non_hvac_gains_once_per_zone() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 20.0;
    snap.x[1] = 26.0;
    solver.restore_state(&snap).unwrap();
    let mut ports = two_zone_ports();
    ports.thermal[0].add(500.0, 0.0, 0.0, ThermalCategory::InternalGain);
    ports.thermal[1].add(250.0, 0.0, 0.0, ThermalCategory::InternalGain);
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    for (zone, capacity) in capacities {
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone)
            .unwrap();
        let category = if capacity >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        acc.add(capacity, 0.0, 0.0, category);
    }
    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();
    let t1 = zone_temp_in_update(&update, ZONE1);
    let t2 = zone_temp_in_update(&update, ZONE2);
    assert!((t1 - 22.0).abs() < 1e-9, "t1={t1}");
    assert!((t2 - 24.0).abs() < 1e-9, "t2={t2}");
}

#[test]
fn integrated_joint_ideal_solve_does_not_subtract_prior_hvac_as_non_hvac() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 20.0;
    snap.x[1] = 26.0;
    solver.restore_state(&snap).unwrap();
    let mut ports = two_zone_ports();
    ports.thermal[0].add(400.0, 0.0, 0.0, ThermalCategory::InternalGain);
    ports.thermal[1].add(200.0, 0.0, 0.0, ThermalCategory::InternalGain);
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut expected = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut expected)
        .unwrap();
    for &(zone, capacity) in &expected {
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone)
            .unwrap();
        let category = if capacity >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        acc.add(capacity, 0.0, 0.0, category);
    }
    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();

    let mut reference_snap = solver.snapshot_state();
    for (zone, non_hvac_w) in [(ZONE1, 400.0), (ZONE2, 200.0)] {
        let input_col = solver.wiring().zone_sensible_input_indices[&zone];
        reference_snap.last_u[input_col] = non_hvac_w;
    }
    let mut reference = solver.clone();
    reference.restore_state(&reference_snap).unwrap();
    let mut expected = Vec::new();
    reference
        .solve_ideal_capacities_for_targets(&requests, &mut expected)
        .unwrap();

    let mut actual = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut actual)
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn simultaneous_comfort_bands_resolve_heating_cooling_and_in_band_zones_together() {
    let env = two_zone_env(18.0, 30.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 18.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 18.0;
    snap.x[1] = 30.0;
    solver.restore_state(&snap).unwrap();
    let mut ports = two_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZONE1,
            target_c: 20.0,
            cooling_band_c: Some(26.0),
        },
        IdealCapacityRequest {
            zone: ZONE2,
            target_c: 20.0,
            cooling_band_c: Some(26.0),
        },
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    let q1 = capacities.iter().find(|(z, _)| *z == ZONE1).unwrap().1;
    let q2 = capacities.iter().find(|(z, _)| *z == ZONE2).unwrap().1;
    assert!(q1 > 0.0, "cold zone needs heating capacity: q1={q1}");
    assert!(q2 < 0.0, "hot zone needs cooling capacity: q2={q2}");
    for (zone, capacity) in capacities {
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone)
            .unwrap();
        let category = if capacity >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        acc.add(capacity, 0.0, 0.0, category);
    }
    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();
    let t1 = zone_temp_in_update(&update, ZONE1);
    let t2 = zone_temp_in_update(&update, ZONE2);
    assert!((t1 - 20.0).abs() < 1e-9, "t1={t1}");
    assert!((t2 - 26.0).abs() < 1e-9, "t2={t2}");
}

/// Runs the coupled two-zone doorway transient for `total_s` at a fixed step
/// `dt_s`, returning the final `(T1, T2, W1, W2)` state.
fn run_coupled_doorway_transient(dt_s: f64, total_s: f64) -> (f64, f64, f64, f64) {
    let temps = [35.0, 5.0];
    let humidity = [0.014, 0.003];
    let caps = [4_000.0, 5_000.0];
    let env = zone_chain_env(2, &temps, dt_s, &humidity);
    let mut env = env;
    let mut thermal = n_zone_doorway_solver(&env, dt_s, &caps, 0.0, None, chain_doorways(2));
    let mut humidity_solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
    let ports = n_zone_ports(2);
    let steps = (total_s / dt_s).round() as usize;
    for _ in 0..steps {
        let thermal_update = thermal
            .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
            .unwrap();
        for &(zone, temp) in &thermal_update.zone_temperatures_c {
            if let Some(z) = env.zones.iter_mut().find(|z| z.id == zone) {
                z.temperature_c = temp;
            }
        }
        env.domains.thermal.set_from(&thermal_update);
        let humidity_update = humidity_solver
            .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
            .unwrap();
        if let Some(payload) = &humidity_update.custom_payload {
            for chunk in payload.as_chunks::<5>().0 {
                let zone = ZoneId(chunk[0] as u16);
                if let Some(z) = env.zones.iter_mut().find(|z| z.id == zone) {
                    z.humidity_ratio = chunk[1];
                }
            }
        }
        env.domains.humidity.set_from(&humidity_update);
    }
    (
        env.zones[0].temperature_c,
        env.zones[1].temperature_c,
        humidity_solver.humidity_ratio(ZoneId(1)),
        humidity_solver.humidity_ratio(ZoneId(2)),
    )
}

#[test]
fn one_pass_doorway_operator_converges_monotonically_to_substepped_reference() {
    let total_s = 3600.0;
    let reference = run_coupled_doorway_transient(1.0, total_s);
    let mut errors = Vec::new();
    for dt_s in [3600.0, 900.0, 300.0, 60.0] {
        let state = run_coupled_doorway_transient(dt_s, total_s);
        let thermal_error = (state.0 - reference.0)
            .abs()
            .max((state.1 - reference.1).abs());
        let humidity_error = (state.2 - reference.2)
            .abs()
            .max((state.3 - reference.3).abs());
        errors.push((dt_s, thermal_error, humidity_error));
    }
    // Refining the step must reduce both errors monotonically.
    for pair in errors.windows(2) {
        let (coarse_dt, coarse_t, coarse_w) = pair[0];
        let (fine_dt, fine_t, fine_w) = pair[1];
        assert!(
            fine_t < coarse_t,
            "thermal error must shrink as dt refines: dt={coarse_dt} err={coarse_t}, \
             dt={fine_dt} err={fine_t}, all={errors:?}"
        );
        assert!(
            fine_w < coarse_w,
            "humidity error must shrink as dt refines: dt={coarse_dt} err={coarse_w}, \
             dt={fine_dt} err={fine_w}, all={errors:?}"
        );
    }
    let (_, coarse_t, coarse_w) = errors[0];
    let (_, fine_t, fine_w) = errors[errors.len() - 1];
    assert!(
        coarse_t < 5.0 && coarse_w < 0.005,
        "explicit bounded errors expected: {errors:?}"
    );
    assert!(
        fine_t < 0.25 && fine_w < 0.0005,
        "refined errors must be small: {errors:?}"
    );
    assert!(coarse_t > 0.0 && coarse_w > 0.0);
}

#[test]
fn coupled_doorway_thermal_hot_loop_allocates_nothing_in_steady_state() {
    let temps = [30.0, 10.0];
    let humidity = [0.008, 0.008];
    let dt_s = 60.0;
    let env = zone_chain_env(2, &temps, dt_s, &humidity);
    let caps = [30_000.0, 40_000.0];
    let mut solver = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), chain_doorways(2));
    let ports = n_zone_ports(2);
    let requests = [
        IdealCapacityRequest {
            zone: ZoneId(1),
            target_c: 22.0,
            cooling_band_c: Some(26.0),
        },
        IdealCapacityRequest {
            zone: ZoneId(2),
            target_c: 20.0,
            cooling_band_c: Some(25.0),
        },
    ];
    let mut capacities = Vec::with_capacity(2);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    for _ in 0..2 {
        solver.prepare_inputs(&ports, &env).unwrap();
        solver
            .solve_ideal_capacities_for_targets(&requests, &mut capacities)
            .unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
    }
    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..20 {
        solver.prepare_inputs(&ports, &env).unwrap();
        solver
            .solve_ideal_capacities_for_targets(&requests, &mut capacities)
            .unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "coupled doorway thermal step allocated {} times over 20 steady-state steps",
        after - before
    );
}

#[test]
fn doorway_schedule_open_fraction_scales_flow_and_rejects_out_of_range() {
    let env = two_zone_env(25.0, 15.0, 20.0);
    let open_config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: vec![DoorwayConfig::new(
            "scheduled_door",
            ZONE1,
            ZONE2,
            0.9,
            2.1,
            DoorwayOpenFraction::Schedule(Box::new(hares_types::ScheduleSource::Constant(0.5))),
        )],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut open = build_two_zone_solver(&env, 25.0, open_config);
    let mut snap = open.snapshot_state();
    snap.x[0] = 25.0;
    snap.x[1] = 15.0;
    open.restore_state(&snap).unwrap();
    let ports = two_zone_ports();
    let update = open
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();
    let record = &update.interzone_exchanges[0];
    assert!((record.open_fraction - 0.5).abs() < 1e-12);
    let full_flow = hares_envelope::brown_solvason_doorway_flow(
        0.9,
        2.1,
        0.60,
        1.0,
        25.0,
        15.0,
        env.weather.pressure_pa(),
        0.008,
        0.008,
    )
    .unwrap()
    .volume_flow_m3_s;
    assert!(
        (record.volume_flow_m3_s - 0.5 * full_flow).abs() < 1e-12,
        "scheduled half-open flow {} vs half of {}",
        record.volume_flow_m3_s,
        full_flow
    );

    let bad_fraction =
        DoorwayOpenFraction::Schedule(Box::new(hares_types::ScheduleSource::Constant(1.5)));
    let err = bad_fraction
        .evaluate(&env)
        .expect_err("the public evaluator must reject an out-of-range scheduled fraction");
    assert!(
        err.to_string().contains("schedule") && err.to_string().contains("fraction"),
        "schedule validation must retain its context: {err}"
    );

    let bad_config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: vec![DoorwayConfig::new(
            "bad_door",
            ZONE1,
            ZONE2,
            0.9,
            2.1,
            bad_fraction,
        )],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut bad = build_two_zone_solver(&env, 25.0, bad_config);
    let err = bad
        .prepare_inputs(&ports, &env)
        .expect_err("an out-of-range scheduled doorway fraction must fail closed");
    assert!(
        err.to_string().contains("open fraction"),
        "doorway schedule failure must name the opening fraction: {err}"
    );
}

#[test]
fn simultaneous_ideal_targets_include_multi_zone_floor_buoyancy_projection() {
    let temps = [20.0, 30.0];
    let humidity = [0.008, 0.008];
    let dt_s = 60.0;
    let env = zone_chain_env(2, &temps, dt_s, &humidity);
    let caps = [50_000.0, 40_000.0];
    let n = 2usize;
    let mut a_c = DMatrix::zeros(n, n);
    let mut b_c = DMatrix::zeros(n, n + 2);
    for (i, &c) in caps.iter().enumerate() {
        a_c[(i, i)] = -10.0 / c;
        b_c[(i, 0)] = 10.0 / c;
        b_c[(i, i + 1)] = 1.0 / c;
    }
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_output_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_sensible_input_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i + 1)).collect(),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: (0..n).map(|i| (ZoneId(i as u16 + 1), caps[i])).collect(),
        node_capacitances: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), caps[i]))
            .collect(),
        node_index: (0..n)
            .map(|i| (hares_envelope::NodeId(i as u32), i))
            .collect(),
        ..Default::default()
    };
    let c_up = 9.482 / (7.238 - 1.0);
    let h_static = 0.948;
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        floor_buoyancy_surfaces: vec![hares_envelope::FloorBuoyancySurface {
            surface_input_col: 3,
            zone_state_row: 0,
            zone_input_col: 1,
            diagnostic_index: None,
            area_m2: 20.0,
            c_up_w_m2_k43: c_up,
            h_static_w_m2_k: h_static,
            x_thresh_k: (h_static / c_up).powi(3),
            r_th_k_w: 0.01,
            temp_from_state: vec![(1, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }],
        doorways: chain_doorways(2),
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver = ThermalSolver::new(model, wiring, config, dt_s, &env, 20.0).unwrap();
    let mut snap = solver.snapshot_state();
    snap.x[0] = 20.0;
    snap.x[1] = 30.0;
    solver.restore_state(&snap).unwrap();
    let mut ports = n_zone_ports(2);
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest {
            zone: ZoneId(1),
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZoneId(2),
            target_c: 24.0,
            cooling_band_c: None,
        },
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    for (zone, capacity) in capacities {
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone)
            .unwrap();
        let category = if capacity >= 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        acc.add(capacity, 0.0, 0.0, category);
    }
    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
        .unwrap();
    let t1 = zone_temp_in_update(&update, ZoneId(1));
    let t2 = zone_temp_in_update(&update, ZoneId(2));
    assert!((t1 - 22.0).abs() < 1e-9, "t1={t1}");
    assert!((t2 - 24.0).abs() < 1e-9, "t2={t2}");
    let snap = solver.snapshot_state();
    let zone_shift = (snap.last_u[1] - snap.floor_buoyancy_pre_u[1]).abs();
    assert!(
        zone_shift > 1e-6,
        "floor-buoyancy projection must be active: {zone_shift} W"
    );
}

#[test]
fn doorway_snapshot_round_trips_mixing_and_rebuilds_operator_for_direct_ideal_solve() {
    let temps = [24.0, 18.0, 21.0];
    let humidity = [0.008; 3];
    let dt_s = 300.0;
    let env = zone_chain_env(3, &temps, dt_s, &humidity);
    let caps = [25_000.0, 22_000.0, 28_000.0];
    let doorways = chain_doorways(3);
    let mut continuous =
        n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), doorways.clone());
    let ports = n_zone_ports(3);
    continuous
        .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
        .expect("doorway step");
    let snapshot = continuous.snapshot_state();
    assert_eq!(snapshot.last_mixing.len(), 2);
    assert!(
        snapshot
            .last_mixing
            .iter()
            .all(|record| record.h_mix_w_k > 0.0),
        "the fixture must carry active doorway mixing"
    );
    // Snapshot records are in deterministic connection-id order.
    assert!(
        snapshot
            .last_mixing
            .windows(2)
            .all(|pair| pair[0].connection_id < pair[1].connection_id)
    );

    let mut restored = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), doorways);
    restored
        .restore_state(&snapshot)
        .expect("valid doorway snapshot restores");
    assert_eq!(restored.snapshot_state(), snapshot);

    let requests = [
        IdealCapacityRequest {
            zone: ZoneId(1),
            target_c: 22.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZoneId(2),
            target_c: 20.0,
            cooling_band_c: None,
        },
        IdealCapacityRequest {
            zone: ZoneId(3),
            target_c: 21.0,
            cooling_band_c: None,
        },
    ];
    let mut continuous_caps = Vec::new();
    let mut restored_caps = Vec::new();
    continuous
        .solve_ideal_capacities_for_targets(&requests, &mut continuous_caps)
        .expect("continuous ideal solve");
    restored
        .solve_ideal_capacities_for_targets(&requests, &mut restored_caps)
        .expect("restored ideal solve");
    assert_eq!(restored_caps.len(), continuous_caps.len());
    for ((zone_a, cap_a), (zone_b, cap_b)) in restored_caps.iter().zip(&continuous_caps) {
        assert_eq!(zone_a, zone_b);
        assert_eq!(cap_a.to_bits(), cap_b.to_bits(), "zone {zone_a:?} capacity");
    }
}

#[test]
fn doorway_snapshot_rejects_malformed_mixing_atomically() {
    let temps = [24.0, 18.0, 21.0];
    let humidity = [0.008; 3];
    let dt_s = 300.0;
    let env = zone_chain_env(3, &temps, dt_s, &humidity);
    let caps = [25_000.0, 22_500.0, 28_000.0];
    let mut solver = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), chain_doorways(3));
    let ports = n_zone_ports(3);
    solver
        .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
        .expect("doorway step");
    let valid = solver.snapshot_state();
    let before = solver.snapshot_state();

    let mut bad_cases: Vec<(hares_envelope::ThermalSnapshot, &str)> = Vec::new();
    let mut bad = valid.clone();
    bad.last_mixing[0].h_mix_w_k = f64::NAN;
    bad_cases.push((bad, "h_mix_w_k"));
    let mut bad = valid.clone();
    bad.last_mixing[0].mass_flow_kg_s = -1.0;
    bad_cases.push((bad, "mass_flow_kg_s"));
    let mut bad = valid.clone();
    bad.last_mixing[0].volume_flow_m3_s = f64::INFINITY;
    bad_cases.push((bad, "volume_flow_m3_s"));
    let mut bad = valid.clone();
    bad.last_mixing[0].open_fraction = 1.5;
    bad_cases.push((bad, "open_fraction"));
    let mut bad = valid.clone();
    bad.last_mixing.swap(0, 1);
    bad_cases.push((bad, "strictly increasing"));
    let mut bad = valid.clone();
    bad.last_mixing[0].connection_id = "unknown-door".to_string();
    bad_cases.push((bad, "unknown doorway connection"));
    let mut bad = valid.clone();
    bad.last_mixing[0].from_zone = bad.last_mixing[0].to_zone;
    bad_cases.push((bad, "connects zone"));
    let mut bad = valid.clone();
    bad.last_mixing[0].from_zone = ZoneId(99);
    bad_cases.push((bad, "configured doorway connects"));
    let mut bad = valid.clone();
    bad.last_mixing.pop();
    bad_cases.push((bad, "last_mixing carries"));
    let mut bad = valid.clone();
    bad.x.pop();
    bad_cases.push((bad, "x length"));
    let mut bad = valid.clone();
    bad.last_u.pop();
    bad_cases.push((bad, "last_u length"));
    let mut bad = valid.clone();
    bad.last_mixing[0].h_mix_w_k = 1.0e300;
    bad_cases.push((bad, "doorway"));
    let mut bad = valid.clone();
    bad.schema_version = 10;
    bad_cases.push((bad, "schema version"));

    for (bad, expected) in bad_cases {
        let err = solver
            .restore_state(&bad)
            .expect_err("malformed doorway snapshot must fail closed");
        assert!(
            err.to_string().contains(expected),
            "error must name '{expected}', got: {err}"
        );
        assert_eq!(
            solver.snapshot_state(),
            before,
            "a rejected doorway restore must leave the solver unchanged"
        );
    }
}
