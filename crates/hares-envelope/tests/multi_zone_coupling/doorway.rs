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
fn doorway_mixing_couples_simultaneously_with_full_column_coupling() {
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
        infiltration: vec![
            (ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 }),
            (ZoneId(2), InfiltrationMethod::Ach { ach: 0.5 }),
        ],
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
        IdealCapacityRequest::fixed(ZoneId(1), 24.0),
        IdealCapacityRequest::fixed(ZoneId(2), 22.0),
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
        "doorway+column-coupling closure {closure} W"
    );
    assert!(
        solver.component_gains().zone_air_balance_residual_w.abs() < 1e-8,
        "indoor-zone balance omitted doorway flow: {} W",
        solver.component_gains().zone_air_balance_residual_w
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE1, 24.0),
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
    ];
    let mut capacities = Vec::new();
    let err = solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .expect_err("a singular sensitivity matrix must fail closed");
    assert!(
        matches!(err, ThermalSolverError::IdealCapacitySolveFailed { .. }),
        "unexpected error: {err}"
    );

    let one_target = [IdealCapacityRequest::fixed(ZONE2, 24.0)];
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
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
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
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
        IdealCapacityRequest::band(ZONE1, 20.0, 26.0),
        IdealCapacityRequest::band(ZONE2, 20.0, 26.0),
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
        IdealCapacityRequest::band(ZoneId(1), 22.0, 26.0),
        IdealCapacityRequest::band(ZoneId(2), 20.0, 25.0),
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
fn simultaneous_ideal_targets_include_multi_zone_interior_convection_projection() {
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
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        interior_convection_surfaces: vec![hares_envelope::InteriorConvectionSurface {
            surface_input_col: 3,
            zone_state_row: 0,
            zone_input_col: 1,
            diagnostic_index: None,
            area_m2: 20.0,
            tilt_deg: 180.0,
            h_static_w_m2_k: 0.948,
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
        IdealCapacityRequest::fixed(ZoneId(1), 22.0),
        IdealCapacityRequest::fixed(ZoneId(2), 24.0),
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
        "interior-convection projection must be active: {zone_shift} W"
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
        IdealCapacityRequest::fixed(ZoneId(1), 22.0),
        IdealCapacityRequest::fixed(ZoneId(2), 20.0),
        IdealCapacityRequest::fixed(ZoneId(3), 21.0),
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

#[expect(
    clippy::too_many_arguments,
    reason = "the doorway fixture takes the solver geometry, weather, recovery, and topology as independent test inputs"
)]
fn scheduled_ventilation_doorway_solver(
    env: &EnvironmentState,
    dt_s: f64,
    capacitances: &[f64],
    ua_ext_w_k: f64,
    infiltration_ach: f64,
    flow_m3_s: f64,
    recovery: f64,
    multi_zone: bool,
    initial_temp_c: f64,
) -> ThermalSolver {
    use hares_envelope::VentilationFlowModel;
    use hares_envelope::thermal_solver::MechanicalVentilationParams;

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
        .expect("base model must be stable");

    let density = hares_physics::air_properties::moist_air_density_kg_m3(
        101_325.0,
        env.weather.outdoor_temp_c,
        env.weather.outdoor_humidity_ratio,
    );
    let factor = MechanicalVentilationParams::forced_sensible_factor_for(true, recovery);
    let unrecovered = density * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
    let g_fan = unrecovered * factor;
    let mut a_v = a_c.clone();
    a_v[(0, 0)] -= g_fan / capacitances[0];
    let mut b_v = b_c.clone();
    b_v[(0, 0)] += g_fan / capacitances[0];
    let flow_models = vec![VentilationFlowModel {
        flow_m3_s,
        forced_conductance_w_k: g_fan,
        unrecovered_conductance_w_k: unrecovered,
        model: StateSpaceModel::from_continuous(&a_v, &b_v, dt_s, &mapping)
            .expect("scheduled flow variant must be stable"),
    }];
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
    let config = ThermalSolverConfig {
        indoor_zone_id: ZoneId(1),
        infiltration: (0..n)
            .map(|i| {
                (
                    ZoneId(i as u16 + 1),
                    InfiltrationMethod::Ach {
                        ach: infiltration_ach,
                    },
                )
            })
            .collect(),
        ventilation: MechanicalVentilationParams {
            flow_schedule_col: Some(0),
            flow_models,
            balanced: true,
            sensible_recovery_efficiency: recovery,
            ..MechanicalVentilationParams::default()
        },
        doorways: chain_doorways(n),
        multi_zone,
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    ThermalSolver::new(model, wiring, config, dt_s, env, initial_temp_c)
        .expect("scheduled ventilation doorway solver constructs")
}

#[test]
fn ventilation_recovery_update_invalidates_doorway_operator_for_direct_ideal_solve() {
    let dt_s = 900.0;
    let flow_m3_s = 0.2;
    let mut env = two_zone_env(26.0, 18.0, 0.0);
    env.time_res = chrono::Duration::seconds(900);
    env.domains.schedule.payload_mut().push(flow_m3_s);
    let ports = n_zone_ports(2);
    let caps = [547_000.0, 547_000.0];
    let requests = [
        IdealCapacityRequest::fixed(ZoneId(1), 22.0),
        IdealCapacityRequest::fixed(ZoneId(2), 20.0),
    ];

    let mut reference = scheduled_ventilation_doorway_solver(
        &env, dt_s, &caps, 43.0, 0.5, flow_m3_s, 0.6, true, 24.0,
    );
    reference
        .prepare_inputs(&ports, &env)
        .expect("reference prepare");
    let mut reference_caps = Vec::new();
    reference
        .solve_ideal_capacities_for_targets(&requests, &mut reference_caps)
        .expect("reference ideal solve");

    let mut live = scheduled_ventilation_doorway_solver(
        &env, dt_s, &caps, 43.0, 0.5, flow_m3_s, 0.0, true, 24.0,
    );
    live.prepare_inputs(&ports, &env).expect("live prepare");
    let mut first_caps = Vec::new();
    live.solve_ideal_capacities_for_targets(&requests, &mut first_caps)
        .expect("initial ideal solve");
    live.set_ventilation_recovery(0.6, 0.0)
        .expect("recovery update");
    let mut live_caps = Vec::new();
    live.solve_ideal_capacities_for_targets(&requests, &mut live_caps)
        .expect("post-update ideal solve");

    let max_diff = reference_caps
        .iter()
        .zip(&live_caps)
        .map(|((_, a), (_, b))| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_diff <= 1e-6,
        "ventilation recovery update must invalidate the cached doorway operator: \
         {live_caps:?} vs {reference_caps:?} (max diff {max_diff} W)"
    );
}

#[test]
fn doorway_snapshot_restore_with_changed_recovery_reproduces_direct_ideal_solve() {
    let dt_s = 60.0;
    let flow_m3_s = 0.4731;
    let mut env = zone_chain_env(3, &[24.0, 10.0, 10.0], dt_s, &[0.008; 3]);
    env.domains.schedule.payload_mut().push(flow_m3_s);
    let ports = n_zone_ports(3);
    let caps = [129_262.0; 3];

    let mut source = scheduled_ventilation_doorway_solver(
        &env, dt_s, &caps, 43.0, 0.0, flow_m3_s, 0.75, false, 21.0,
    );
    source.prepare_inputs(&ports, &env).expect("source prepare");
    let snapshot = source.snapshot_state();
    assert_eq!(snapshot.active_flow_model, Some(0), "fan variant selected");
    assert!(
        snapshot
            .last_mixing
            .iter()
            .any(|record| record.h_mix_w_k > 0.0),
        "fixture must carry active doorway mixing"
    );

    let mut target = scheduled_ventilation_doorway_solver(
        &env, dt_s, &caps, 43.0, 0.0, flow_m3_s, 0.0, false, 21.0,
    );
    target.restore_state(&snapshot).expect("restore succeeds");

    let requests = [
        IdealCapacityRequest::fixed(ZoneId(1), 22.0),
        IdealCapacityRequest::fixed(ZoneId(2), 20.0),
        IdealCapacityRequest::fixed(ZoneId(3), 21.0),
    ];
    let mut source_caps = Vec::new();
    let mut target_caps = Vec::new();
    source
        .solve_ideal_capacities_for_targets(&requests, &mut source_caps)
        .expect("source ideal solve");
    target
        .solve_ideal_capacities_for_targets(&requests, &mut target_caps)
        .expect("target ideal solve");

    for ((zone_a, cap_a), (zone_b, cap_b)) in target_caps.iter().zip(&source_caps) {
        assert_eq!(zone_a, zone_b);
        assert_eq!(
            cap_a.to_bits(),
            cap_b.to_bits(),
            "restored direct ideal solve differs for {zone_a:?}: {cap_a} vs {cap_b}"
        );
    }
}

#[test]
fn complementary_heating_and_cooling_targets_merge_into_a_comfort_band() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let prepare = || {
        let mut solver = build_two_zone_solver(&env, 20.0, config.clone());
        solver
            .prepare_inputs(&two_zone_ports(), &env)
            .expect("prepare succeeds");
        solver
    };

    let mut split = prepare();
    let split_requests = [
        IdealCapacityRequest::heating(ZONE1, 22.0),
        IdealCapacityRequest::cooling(ZONE1, 26.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
    ];
    let mut split_caps = Vec::new();
    split
        .solve_ideal_capacities_for_targets(&split_requests, &mut split_caps)
        .expect("complementary targets merge");

    let mut band = prepare();
    let band_requests = [
        IdealCapacityRequest::band(ZONE1, 22.0, 26.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
    ];
    let mut band_caps = Vec::new();
    band.solve_ideal_capacities_for_targets(&band_requests, &mut band_caps)
        .expect("explicit band solves");
    assert_eq!(split_caps.len(), 2);
    for ((split_zone, split_capacity), (band_zone, band_capacity)) in
        split_caps.iter().zip(&band_caps)
    {
        assert_eq!(split_zone, band_zone);
        assert!(
            (split_capacity - band_capacity).abs() < 1e-9,
            "merged heating+cooling band must match the explicit band: {split_caps:?} vs {band_caps:?}"
        );
    }

    let mut dedup = prepare();
    let duplicate_requests = [
        IdealCapacityRequest::band(ZONE1, 22.0, 26.0),
        IdealCapacityRequest::heating(ZONE1, 22.0),
        IdealCapacityRequest::cooling(ZONE1, 26.0),
    ];
    let mut caps = Vec::new();
    dedup
        .solve_ideal_capacities_for_targets(&duplicate_requests, &mut caps)
        .expect("single bounds equal to band bounds dedupe");
    assert_eq!(caps.len(), 1);
}

#[test]
fn conflicting_or_inverted_ideal_targets_fail_closed() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    solver
        .prepare_inputs(&two_zone_ports(), &env)
        .expect("prepare succeeds");
    let mut caps = Vec::new();

    let same_axis = [
        IdealCapacityRequest::heating(ZONE1, 22.0),
        IdealCapacityRequest::heating(ZONE1, 24.0),
    ];
    let err = solver
        .solve_ideal_capacities_for_targets(&same_axis, &mut caps)
        .expect_err("two different heating targets must fail closed");
    assert!(
        matches!(err, ThermalSolverError::ConflictingIdealCapacityTargets { zone, .. } if zone == ZONE1),
        "unexpected error: {err}"
    );

    let inverted = [
        IdealCapacityRequest::heating(ZONE1, 26.0),
        IdealCapacityRequest::cooling(ZONE1, 22.0),
    ];
    let err = solver
        .solve_ideal_capacities_for_targets(&inverted, &mut caps)
        .expect_err("an inverted complementary band must fail closed");
    assert!(
        matches!(err, ThermalSolverError::InvalidIdealCapacityBand { zone, heating_c, cooling_c } if zone == ZONE1 && heating_c == 26.0 && cooling_c == 22.0),
        "unexpected error: {err}"
    );

    let fixed_conflict = [
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::heating(ZONE1, 22.0),
    ];
    let err = solver
        .solve_ideal_capacities_for_targets(&fixed_conflict, &mut caps)
        .expect_err("a fixed target conflicting with a single bound must fail closed");
    assert!(
        matches!(err, ThermalSolverError::ConflictingIdealCapacityTargets { zone, .. } if zone == ZONE1),
        "unexpected error: {err}"
    );
}

#[test]
fn one_sided_targets_float_without_artificial_cooling_or_heating() {
    let env = two_zone_env(25.0, 25.0, 10.0);
    let ports = two_zone_ports();
    let joint_config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut joint = build_two_zone_solver(&env, 25.0, joint_config);
    joint.prepare_inputs(&ports, &env).expect("prepare");
    for request in [
        IdealCapacityRequest::heating(ZONE1, 22.0),
        IdealCapacityRequest::cooling(ZONE1, 26.0),
    ] {
        let mut caps = Vec::new();
        joint
            .solve_ideal_capacities_for_targets(&[request], &mut caps)
            .expect("one-sided solve succeeds");
        assert_eq!(
            caps[0].1, 0.0,
            "{request:?} must stay inactive above/below its bound"
        );
    }

    let single_config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut single = build_two_zone_solver(&env, 25.0, single_config);
    single.prepare_inputs(&ports, &env).expect("prepare");
    for request in [
        IdealCapacityRequest::heating(ZONE1, 22.0),
        IdealCapacityRequest::cooling(ZONE1, 26.0),
    ] {
        let mut caps = Vec::new();
        single
            .solve_ideal_capacities_for_targets(&[request], &mut caps)
            .expect("single-zone one-sided solve succeeds");
        assert_eq!(
            caps[0].1, 0.0,
            "{request:?} must clamp the wrong-direction scalar capacity to zero"
        );
    }
}

/// Combining an open doorway operator with interior exchange and TARP
/// convection must preserve column-major TARP response layout so committed
/// TARP flux closes its backward-Euler balance for both closed and open doors.
#[test]
fn tarp_flux_closes_with_open_doorway_and_interior_exchange() {
    use hares_envelope::{
        InteriorConvectionSurface, InteriorExchangeConfig, InteriorRadiationEnclosure,
        InteriorRadiationSurface,
    };
    use hares_types::{DomainUpdate, THERMAL};

    let build_solver = |env: &EnvironmentState, dt_s: f64, with_tarp: bool, open_fraction: f64| {
        let caps = [50_000.0_f64, 40_000.0];
        let n = 2usize;
        let mut a_c = DMatrix::zeros(n, n);
        let mut b_c = DMatrix::zeros(n, 5);
        for (i, &c) in caps.iter().enumerate() {
            a_c[(i, i)] = -10.0 / c;
            b_c[(i, 0)] = 10.0 / c;
            b_c[(i, i + 1)] = 1.0 / c;
            b_c[(i, i + 3)] = 0.00005;
        }
        let mapping = OutputMapping {
            output_count: n,
            node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: [(ZONE1, 0), (ZONE2, 1)].into_iter().collect(),
            zone_output_indices: [(ZONE1, 0), (ZONE2, 1)].into_iter().collect(),
            zone_sensible_input_indices: [(ZONE1, 1), (ZONE2, 2)].into_iter().collect(),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: [(ZONE1, caps[0]), (ZONE2, caps[1])].into_iter().collect(),
            ..Default::default()
        };
        let radiation_surfaces = vec![
            InteriorRadiationSurface {
                input_col: 3,
                area_m2: 10.0,
                emissivity: 0.9,
                r_th_k_w: 0.01,
                temp_from_state: vec![],
                temp_from_ext: vec![],
                cross_surface_inputs: vec![],
            },
            InteriorRadiationSurface {
                input_col: 4,
                area_m2: 10.0,
                emissivity: 0.9,
                r_th_k_w: 0.01,
                temp_from_state: vec![],
                temp_from_ext: vec![],
                cross_surface_inputs: vec![],
            },
        ];
        let interior_exchange = InteriorExchangeConfig {
            radiation_surfaces,
            radiation_enclosures: vec![InteriorRadiationEnclosure {
                surface_start: 0,
                surface_len: 2,
            }],
            window_surfaces: vec![],
        };
        let convection = if with_tarp {
            vec![
                InteriorConvectionSurface {
                    surface_input_col: 3,
                    zone_state_row: 0,
                    zone_input_col: 1,
                    diagnostic_index: None,
                    area_m2: 10.0,
                    tilt_deg: 180.0,
                    h_static_w_m2_k: 0.948,
                    r_th_k_w: 0.01,
                    temp_from_state: vec![],
                    temp_from_ext: vec![],
                    cross_surface_inputs: vec![],
                },
                InteriorConvectionSurface {
                    surface_input_col: 4,
                    zone_state_row: 1,
                    zone_input_col: 2,
                    diagnostic_index: None,
                    area_m2: 10.0,
                    tilt_deg: 90.0,
                    h_static_w_m2_k: 0.948,
                    r_th_k_w: 0.01,
                    temp_from_state: vec![],
                    temp_from_ext: vec![],
                    cross_surface_inputs: vec![],
                },
            ]
        } else {
            vec![]
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE1,
            interior_exchange,
            interior_convection_surfaces: convection,
            doorways: vec![DoorwayConfig::new(
                "door",
                ZONE1,
                ZONE2,
                0.9,
                2.1,
                DoorwayOpenFraction::Constant(open_fraction),
            )],
            ..ThermalSolverConfig::new(ZONE1)
        };
        let mut solver = ThermalSolver::new(model, wiring, config, dt_s, env, 20.0).unwrap();
        let mut snap = solver.snapshot_state();
        for (i, z) in env.zones.iter().enumerate() {
            snap.x[i] = z.temperature_c;
        }
        solver.restore_state(&snap).unwrap();
        solver
    };

    let dt_s = 60.0;
    let mut env = zone_chain_env(2, &[20.0, 30.0], dt_s, &[0.008, 0.008]);
    env.weather.outdoor_temp_c = 10.0;
    env.weather.sky_temp_c = 5.0;
    env.weather.ground_temp_c = 10.0;
    env.weather.wind_speed_m_s = 0.0;

    for open_fraction in [0.0_f64, 1.0] {
        let mut with_tarp = build_solver(&env, dt_s, true, open_fraction);
        let mut without_tarp = build_solver(&env, dt_s, false, open_fraction);
        let ports = two_zone_ports();
        with_tarp.prepare_inputs(&ports, &env).unwrap();
        without_tarp.prepare_inputs(&ports, &env).unwrap();
        let mut out_with = DomainUpdate::empty(THERMAL);
        with_tarp.integrate(&ports, &env, &mut out_with).unwrap();
        let mut out_without = DomainUpdate::empty(THERMAL);
        without_tarp
            .integrate(&ports, &env, &mut out_without)
            .unwrap();
        let with = with_tarp.snapshot_state();
        let without = without_tarp.snapshot_state();
        for (idx, tarp) in with_tarp
            .config()
            .interior_convection_surfaces
            .iter()
            .enumerate()
        {
            let actual_q =
                without.last_u[tarp.surface_input_col] - with.last_u[tarp.surface_input_col];
            let surface_temp = tarp.r_th_k_w * with.last_u[tarp.surface_input_col];
            let delta_t = surface_temp - with.x[tarp.zone_state_row];
            let prepared =
                hares_physics::film_coefficients::InteriorConvectionPrepared::new(tarp.tilt_deg);
            let expected_q =
                (prepared.h_w_m2_k(delta_t) - tarp.h_static_w_m2_k) * tarp.area_m2 * delta_t;
            assert!(
                (actual_q - expected_q).abs() < 1e-8,
                "open_fraction={open_fraction} surface {idx}: committed TARP flux {actual_q} W \
                 does not satisfy backward-Euler balance {expected_q} W"
            );
        }
    }
}

/// A doorway restore's staged commit installs the mixing records, sensor
/// flows, and proved doorway operator with zero allocations.
#[test]
fn doorway_commit_restore_allocates_nothing() {
    let temps = [24.0, 18.0, 21.0];
    let humidity = [0.008; 3];
    let dt_s = 300.0;
    let env = zone_chain_env(3, &temps, dt_s, &humidity);
    let caps = [25_000.0, 22_000.0, 28_000.0];
    let mut source = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), chain_doorways(3));
    let ports = n_zone_ports(3);
    source
        .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
        .expect("doorway step");
    let snapshot = source.snapshot_state();
    assert!(
        snapshot
            .last_mixing
            .iter()
            .any(|record| record.h_mix_w_k > 0.0),
        "precondition: the snapshot carries active doorway mixing"
    );

    let mut target = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, Some(0.5), chain_doorways(3));
    let prepared = target
        .prepare_restore(&snapshot)
        .expect("doorway restore prepares");
    let before = thread_allocations().expect("the test installs the counting allocator");
    target.commit_restore(prepared);
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "doorway commit_restore allocated {} times",
        after - before
    );
    assert_eq!(target.snapshot_state(), snapshot);
}

/// Restoring active doorways without a fixed column coupling must still
/// rehydrate a cloned solver's Woodbury scratch for a later roster change.
#[test]
fn doorway_restore_rehydrates_woodbury_scratch_before_later_coupling() {
    let temps = [24.0, 18.0];
    let humidity = [0.008; 2];
    let dt_s = 300.0;
    let env = zone_chain_env(2, &temps, dt_s, &humidity);
    let caps = [25_000.0, 22_000.0];
    let mut source = n_zone_doorway_solver(&env, dt_s, &caps, 20.0, None, chain_doorways(2));
    source
        .resolve_new(&n_zone_ports(2), &env, Duration::from_secs_f64(dt_s))
        .expect("doorway step");
    let snapshot = source.snapshot_state();
    assert!(
        snapshot
            .last_mixing
            .iter()
            .any(|record| record.h_mix_w_k > 0.0),
        "precondition: the snapshot carries active doorway mixing"
    );
    assert!(
        snapshot.last_coupling.is_empty(),
        "precondition: the snapshot has no fixed column coupling"
    );

    let mut target_template =
        n_zone_doorway_solver(&env, dt_s, &caps, 20.0, None, chain_doorways(2));
    target_template
        .set_ventilation_flow(0.1)
        .expect("primary-zone coupling applies");
    target_template
        .prepare_inputs(&n_zone_ports(2), &env)
        .expect("warm the single-coupling operator before cloning");
    let reference_snapshot = target_template.snapshot_state();
    assert!(
        !reference_snapshot.last_coupling.is_empty(),
        "precondition: the control snapshot already has one fixed column coupling"
    );
    let mut target = target_template.clone();
    target
        .restore_state(&snapshot)
        .expect("doorway restore succeeds");
    let mut roster = VentilationRosterUpdate::from_solver_config(target.config());
    roster.primary_flow_m3_s = 0.1;
    roster.zone_flows_m3_s.insert(ZONE2, 0.05);
    target
        .apply_ventilation_roster(roster.clone())
        .expect("a later roster change adds a second fixed column coupling");

    let before = thread_allocations().expect("the test installs the counting allocator");
    target
        .prepare_inputs(&n_zone_ports(2), &env)
        .expect("first two-coupling prepare after restore succeeds");
    let after = thread_allocations().expect("the test installs the counting allocator");
    let restored_allocations = after - before;

    let mut reference = target_template.clone();
    reference
        .restore_state(&reference_snapshot)
        .expect("the already-coupled control restore succeeds");
    reference
        .apply_ventilation_roster(roster)
        .expect("the control receives the same final roster");
    let before = thread_allocations().expect("the test installs the counting allocator");
    reference
        .prepare_inputs(&n_zone_ports(2), &env)
        .expect("the control's first two-coupling prepare succeeds");
    let after = thread_allocations().expect("the test installs the counting allocator");
    let reference_allocations = after - before;
    assert_eq!(
        restored_allocations, reference_allocations,
        "restoring without an existing coupling added allocations: no-coupling \
         restore={restored_allocations}, already-coupled control={reference_allocations}"
    );
}
