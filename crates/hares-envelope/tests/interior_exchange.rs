//! Behavioural tests for the exact-T^4 interior longwave and dynamic
//! ISO 15099 window-convection interior-exchange projection.
//!
//! The fixture in `common` assembles a real three-surface StarMesh enclosure
//! (two opaque precomputed-RC surfaces plus one simple-window glass node with
//! its floating Schur map) through the same envelope assembly the production
//! solver builder consumes.

mod common;

use std::time::Duration;

use hares_envelope::ThermalSolver;
use hares_types::{
    DomainSolver, DomainUpdate, PortSlots, THERMAL, ThermalAccumulator, ThermalCategory, ZoneId,
};

const ZONE: ZoneId = ZoneId(1);
const DT_S: f64 = 300.0;

fn empty_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    }
}

fn gain_ports(sensible_w: f64) -> PortSlots {
    let mut ports = empty_ports();
    ports.thermal[0].add(
        sensible_w,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    ports
}

fn integrate(
    solver: &mut ThermalSolver,
    ports: &PortSlots,
    env: &hares_types::EnvironmentState,
) -> f64 {
    let mut out = DomainUpdate::empty(THERMAL);
    solver
        .integrate(ports, env, &mut out)
        .expect("integrate succeeds");
    out.zone_temperatures_c
        .iter()
        .find(|(zone, _)| *zone == ZONE)
        .map(|(_, temp)| *temp)
        .expect("the zone temperature is reported")
}

fn restore_uniform_state(solver: &mut ThermalSolver, temperature_c: f64) {
    let mut snapshot = solver.snapshot_state();
    snapshot.x.fill(temperature_c);
    solver.restore_state(&snapshot).expect("restore succeeds");
}

#[test]
fn isothermal_step_with_exchange_matches_the_baseline_solver_within_machine_precision() {
    for (enable_exchange, enable_tarp, label) in [
        (true, false, "longwave and window exchange only"),
        (true, true, "longwave, window exchange, and TARP"),
    ] {
        let (mut reference, env, _) =
            common::interior_exchange_solver(DT_S, 20.0, 20.0, false, enable_tarp);
        let (mut exchanged, _, _) =
            common::interior_exchange_solver(DT_S, 20.0, 20.0, enable_exchange, enable_tarp);
        restore_uniform_state(&mut reference, 20.0);
        restore_uniform_state(&mut exchanged, 20.0);
        let mut env = env;
        env.weather.outdoor_temp_c = 20.0;
        env.weather.sky_temp_c = 20.0;
        env.weather.ground_temp_c = 20.0;
        env.weather.wind_speed_m_s = 0.0;
        env.zones[0].humidity_ratio = 0.008;
        env.time_res = chrono::Duration::milliseconds((DT_S * 1000.0) as i64);

        let ports = empty_ports();
        let reference_out = reference
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .expect("reference resolve");
        let exchanged_out = exchanged
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .expect("exchange resolve");
        for ((_, reference_temp), (_, exchanged_temp)) in reference_out
            .zone_temperatures_c
            .iter()
            .zip(exchanged_out.zone_temperatures_c.iter())
        {
            assert!(
                (exchanged_temp - reference_temp).abs() < 1e-10,
                "{label}: isothermal zone temperature must match the baseline: \
                 actual={exchanged_temp}, baseline={reference_temp}"
            );
        }

        let reference_snapshot = reference.snapshot_state();
        let exchanged_snapshot = exchanged.snapshot_state();
        assert_eq!(
            exchanged_snapshot.x.len(),
            reference_snapshot.x.len(),
            "{label}: state lengths"
        );
        for (row, (actual, expected)) in exchanged_snapshot
            .x
            .iter()
            .zip(reference_snapshot.x.iter())
            .enumerate()
        {
            assert!(
                (actual - expected).abs() < 1e-10,
                "{label}: isothermal step state row {row} must match the unexchanged solver: \
                 actual={actual}, expected={expected}"
            );
        }
        for (col, (actual, expected)) in exchanged_snapshot
            .last_u
            .iter()
            .zip(reference_snapshot.last_u.iter())
            .enumerate()
        {
            assert!(
                (actual - expected).abs() < 1e-9,
                "{label}: isothermal step input column {col} must carry no interior-exchange \
                 transfer: actual={actual}, expected={expected}"
            );
        }
    }
}

fn run_one_step_with_humidity(humidity_ratio: f64, enable_exchange: bool) -> (Vec<f64>, Vec<f64>) {
    let (mut solver, mut env, _) =
        common::interior_exchange_solver(DT_S, 22.0, 0.0, enable_exchange, true);
    restore_uniform_state(&mut solver, 22.0);
    env.zones[0].humidity_ratio = humidity_ratio;
    env.time_res = chrono::Duration::milliseconds((DT_S * 1000.0) as i64);
    solver
        .prepare_inputs(&empty_ports(), &env)
        .expect("prepare succeeds");
    let _ = integrate(&mut solver, &empty_ports(), &env);
    let snapshot = solver.snapshot_state();
    (snapshot.x, snapshot.last_u)
}

#[test]
fn zone_humidity_ratio_changes_only_the_dynamic_window_exchange() {
    let (dry_with_exchange, _) = run_one_step_with_humidity(0.002, true);
    let (humid_with_exchange, _) = run_one_step_with_humidity(0.015, true);
    let max_difference = dry_with_exchange
        .iter()
        .zip(humid_with_exchange.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_difference > 1e-8,
        "changing the solved zone humidity must change the window interior film and the \
         step state: max state difference {max_difference} K"
    );

    let (dry_without_exchange, dry_last_u) = run_one_step_with_humidity(0.002, false);
    let (humid_without_exchange, humid_last_u) = run_one_step_with_humidity(0.015, false);
    assert_eq!(dry_without_exchange, humid_without_exchange);
    assert_eq!(dry_last_u, humid_last_u);
}

fn run_sequence(
    solver: &mut ThermalSolver,
    env: &hares_types::EnvironmentState,
    steps: usize,
    gain_w: f64,
) {
    let ports = gain_ports(gain_w);
    for _ in 0..steps {
        solver
            .prepare_inputs(&ports, env)
            .expect("prepare succeeds");
        let _ = integrate(solver, &ports, env);
    }
}

#[test]
fn repeated_runs_are_deterministic_bitwise() {
    let (mut first, env, _) = common::interior_exchange_solver(DT_S, 22.0, 0.0, true, true);
    let (mut second, _, _) = common::interior_exchange_solver(DT_S, 22.0, 0.0, true, true);
    run_sequence(&mut first, &env, 6, 400.0);
    run_sequence(&mut second, &env, 6, 400.0);
    assert_eq!(first.snapshot_state(), second.snapshot_state());
}

#[test]
fn checkpoint_restore_preserves_the_interior_exchange_trajectory_bitwise() {
    let (mut source, env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    run_sequence(&mut source, &env, 3, 500.0);
    let snapshot = source.snapshot_state();

    // The target assembles from a different humidity environment; the first
    // prepare after restore must refresh the window film from the same env the
    // source continues on.
    let (mut target, mut other_env, _) =
        common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    other_env.zones[0].humidity_ratio = 0.016;
    other_env.time_res = env.time_res;
    run_sequence(&mut target, &other_env, 2, 500.0);
    target.restore_state(&snapshot).expect("restore succeeds");

    run_sequence(&mut source, &env, 5, 500.0);
    run_sequence(&mut target, &env, 5, 500.0);
    assert_eq!(source.snapshot_state(), target.snapshot_state());
}

#[test]
fn free_float_zone_air_balance_residual_closes_under_interior_exchange() {
    let (mut solver, env, _) = common::interior_exchange_solver(DT_S, 26.0, 0.0, true, true);
    let ports = gain_ports(350.0);
    for step in 0..8 {
        solver
            .prepare_inputs(&ports, &env)
            .expect("prepare succeeds");
        let _ = integrate(&mut solver, &ports, &env);
        let residual = solver.component_gains().zone_air_balance_residual_w;
        assert!(
            residual.abs() < 1e-8,
            "step {step}: free-float zone-air balance residual must close under the exact \
             longwave and window transfers, got {residual:.3e} W"
        );
    }
}

#[test]
fn opaque_tarp_flux_closes_against_the_full_radiation_reconstruction() {
    for ach in [None, Some(0.5)] {
        let (mut with_tarp, env, _) =
            common::interior_exchange_solver_with_ach(DT_S, 26.0, 0.0, true, true, ach);
        let (mut without_tarp, _, _) =
            common::interior_exchange_solver_with_ach(DT_S, 26.0, 0.0, true, false, ach);
        restore_uniform_state(&mut with_tarp, 26.0);
        restore_uniform_state(&mut without_tarp, 26.0);
        let ports = gain_ports(350.0);
        with_tarp
            .prepare_inputs(&ports, &env)
            .expect("prepare with TARP");
        without_tarp
            .prepare_inputs(&ports, &env)
            .expect("prepare without TARP");
        let _ = integrate(&mut with_tarp, &ports, &env);
        let _ = integrate(&mut without_tarp, &ports, &env);
        let with = with_tarp.snapshot_state();
        let without = without_tarp.snapshot_state();
        let config = with_tarp.config();

        for (surface_idx, tarp) in config.interior_convection_surfaces.iter().enumerate() {
            let actual_q =
                without.last_u[tarp.surface_input_col] - with.last_u[tarp.surface_input_col];
            let radiation = &config.interior_exchange.radiation_surfaces[surface_idx];
            let mut surface_temp = radiation.r_th_k_w * with.last_u[radiation.input_col];
            for &(row, weight) in &radiation.temp_from_state {
                surface_temp += weight * with.x[row];
            }
            for &(col, weight) in &radiation.temp_from_ext {
                surface_temp += weight * with.last_u[col];
            }
            for &(col, weight) in &radiation.cross_surface_inputs {
                surface_temp += weight * with.last_u[col];
            }
            let delta_t = surface_temp - with.x[tarp.zone_state_row];
            let prepared =
                hares_physics::film_coefficients::InteriorConvectionPrepared::new(tarp.tilt_deg);
            let expected_q =
                (prepared.h_w_m2_k(delta_t) - tarp.h_static_w_m2_k) * tarp.area_m2 * delta_t;
            assert!(
                (actual_q - expected_q).abs() < 1e-8,
                "surface {surface_idx}, infiltration {ach:?}: committed TARP flux {actual_q} W \
                 does not satisfy the backward-Euler balance {expected_q} W at the fully \
                 reconstructed final state (surface {surface_temp} C, zone {} C, delta {delta_t} K)",
                with.x[tarp.zone_state_row]
            );
        }
    }
}

#[test]
fn checkpoint_restore_does_not_replay_capacity_exchange_from_another_state() {
    let (mut source, env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    run_sequence(&mut source, &env, 3, 500.0);
    let snapshot = source.snapshot_state();

    let (mut restored, _, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    let mut ports = gain_ports(300.0);
    restored
        .prepare_inputs(&ports, &env)
        .expect("prepare the capacity cache");
    let capacity_w = restored.solve_ideal_capacity_for_target(ZONE, 21.0);
    ports.thermal[0].add(
        capacity_w,
        0.0,
        0.0,
        if capacity_w > 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        },
    );

    let (mut clean, _, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    restored
        .restore_state(&snapshot)
        .expect("restore over a populated capacity cache");
    clean
        .restore_state(&snapshot)
        .expect("restore without a capacity cache");

    let restored_temp = integrate(&mut restored, &ports, &env);
    let clean_temp = integrate(&mut clean, &ports, &env);
    assert_eq!(
        restored_temp.to_bits(),
        clean_temp.to_bits(),
        "restoring a different thermal state must not replay the old state's capacity exchange: \
         cached restore={restored_temp}, clean restore={clean_temp}"
    );
    assert_eq!(
        restored.snapshot_state(),
        clean.snapshot_state(),
        "the restored continuation must be independent of pre-restore capacity-cache history"
    );
}

#[test]
fn capacity_cache_miss_does_not_change_the_delivered_step() {
    let (mut solved, env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    let (mut direct, _, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    run_sequence(&mut solved, &env, 3, 500.0);
    run_sequence(&mut direct, &env, 3, 500.0);

    let mut solved_ports = gain_ports(300.0);
    let mut direct_ports = solved_ports.clone();
    solved
        .prepare_inputs(&solved_ports, &env)
        .expect("prepare the capacity solve");
    direct
        .prepare_inputs(&direct_ports, &env)
        .expect("prepare the direct step");
    let requested_w = solved.solve_ideal_capacity_for_target(ZONE, 21.0);
    assert!(
        requested_w < 0.0,
        "the fixture must request cooling so half delivery forces a replay miss: {requested_w} W"
    );
    let delivered_w = 0.5 * requested_w;
    let category = if delivered_w > 0.0 {
        ThermalCategory::HvacHeating
    } else {
        ThermalCategory::HvacCooling
    };
    solved_ports.thermal[0].add(delivered_w, 0.0, 0.0, category);
    direct_ports.thermal[0].add(delivered_w, 0.0, 0.0, category);

    let solved_temp = integrate(&mut solved, &solved_ports, &env);
    let direct_temp = integrate(&mut direct, &direct_ports, &env);
    assert_eq!(
        solved_temp.to_bits(),
        direct_temp.to_bits(),
        "a mismatched capacity cache must not change the step for identical delivered ports: \
         cached={solved_temp}, direct={direct_temp} (requested {requested_w} W, delivered \
         {delivered_w} W)"
    );
    assert_eq!(solved.snapshot_state().x, direct.snapshot_state().x);
    assert_eq!(
        solved.snapshot_state().last_u,
        direct.snapshot_state().last_u
    );
}

#[test]
fn checkpoint_restore_preserves_environment_for_immediate_ideal_capacity() {
    let (mut source, mut env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    env.zones[0].humidity_ratio = 0.016;
    env.weather.pressure_kpa = 85.0;
    run_sequence(&mut source, &env, 3, 500.0);
    let expected = source.solve_ideal_capacity_for_target(ZONE, 21.0);
    let snapshot = source.snapshot_state();

    let (mut restored, _, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    restored
        .restore_state_with_environment(&snapshot, &env)
        .expect("restore succeeds");
    let actual = restored.solve_ideal_capacity_for_target(ZONE, 21.0);

    assert_eq!(
        actual.to_bits(),
        expected.to_bits(),
        "the first post-restore capacity must use the checkpoint step's pressure and humidity: \
         restored={actual}, source={expected}"
    );
}

#[test]
fn failed_prepare_preserves_the_committed_window_environment_for_capacity() {
    let (mut solver, mut env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    env.weather.pressure_kpa = 95.0;
    env.zones[0].humidity_ratio = 0.006;
    let ports = gain_ports(300.0);
    solver
        .prepare_inputs(&ports, &env)
        .expect("prepare the committed step");
    let committed = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    let committed_snapshot = solver.snapshot_state();

    let mut invalid_ports = ports.clone();
    invalid_ports.thermal[0].add(f64::INFINITY, 0.0, 0.0, ThermalCategory::InternalGain);
    let mut changed_env = env.clone();
    changed_env.weather.pressure_kpa = 85.0;
    changed_env.zones[0].humidity_ratio = 0.016;
    solver
        .prepare_inputs(&invalid_ports, &changed_env)
        .expect_err("the non-finite port must fail preparation");

    assert_eq!(solver.snapshot_state(), committed_snapshot);
    assert_eq!(
        solver.solve_ideal_capacity_for_target(ZONE, 21.0).to_bits(),
        committed.to_bits(),
        "a failed prepare must roll back the failed step's pressure and humidity capture"
    );
}

#[test]
fn failed_integrate_preserves_the_committed_window_environment_for_capacity() {
    let (mut solver, mut env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    env.weather.pressure_kpa = 95.0;
    env.zones[0].humidity_ratio = 0.006;
    let ports = gain_ports(300.0);
    solver
        .prepare_inputs(&ports, &env)
        .expect("prepare the committed step");
    let committed = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    let committed_snapshot = solver.snapshot_state();

    let mut invalid_ports = ports.clone();
    invalid_ports.thermal[0].add(f64::INFINITY, 0.0, 0.0, ThermalCategory::InternalGain);
    let mut changed_env = env.clone();
    changed_env.weather.pressure_kpa = 85.0;
    changed_env.zones[0].humidity_ratio = 0.016;
    let mut out = DomainUpdate::empty(THERMAL);
    solver
        .integrate(&invalid_ports, &changed_env, &mut out)
        .expect_err("the non-finite port must fail integration");

    assert_eq!(solver.snapshot_state(), committed_snapshot);
    assert_eq!(
        solver.solve_ideal_capacity_for_target(ZONE, 21.0).to_bits(),
        committed.to_bits(),
        "a failed integrate must roll back the failed step's pressure and humidity capture"
    );

    let mut invalid_humidity = env.clone();
    invalid_humidity.zones[0].humidity_ratio = f64::NAN;
    let err = solver
        .integrate(&ports, &invalid_humidity, &mut out)
        .expect_err("non-finite window-zone humidity must fail integration");
    assert!(
        err.to_string().contains("humidity ratio"),
        "unexpected error: {err}"
    );
    assert_eq!(solver.snapshot_state(), committed_snapshot);
    assert_eq!(
        solver.solve_ideal_capacity_for_target(ZONE, 21.0).to_bits(),
        committed.to_bits(),
        "rejecting non-finite humidity must preserve the committed solve state"
    );
}

#[test]
fn environment_restore_rejects_invalid_window_film_inputs_without_mutation() {
    let (mut solver, env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    run_sequence(&mut solver, &env, 2, 500.0);
    let expected = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    let before = solver.snapshot_state();

    let (mut source, source_env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    run_sequence(&mut source, &source_env, 5, 500.0);
    let source_snapshot = source.snapshot_state();
    let mut missing_zone = env.clone();
    missing_zone.zones.clear();
    let mut invalid_pressure = env.clone();
    invalid_pressure.weather.pressure_kpa = f64::NAN;
    let mut invalid_humidity = env.clone();
    invalid_humidity.zones[0].humidity_ratio = f64::NAN;
    for (label, invalid_env) in [
        ("missing zone", missing_zone),
        ("non-finite pressure", invalid_pressure),
        ("non-finite humidity", invalid_humidity),
    ] {
        let err = solver
            .restore_state_with_environment(&source_snapshot, &invalid_env)
            .expect_err("invalid window-film inputs must be rejected");
        assert!(
            err.to_string().contains("window interior convection"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(solver.snapshot_state(), before, "{label}: state mutated");
        assert_eq!(
            solver.solve_ideal_capacity_for_target(ZONE, 21.0).to_bits(),
            expected.to_bits(),
            "{label}: a rejected environment restore must preserve the current solve state"
        );
    }
}

#[test]
fn construction_rejects_negative_initial_window_humidity() {
    let err = common::interior_exchange_solver_with_initial_humidity(DT_S, 25.0, 0.0, -0.001)
        .expect_err("negative initial window-zone humidity must fail construction");
    assert!(
        err.to_string().contains("humidity ratio"),
        "unexpected construction error: {err}"
    );
}

#[test]
fn construction_rejects_invalid_initial_window_pressure() {
    for pressure_pa in [0.0, -1.0, f64::NAN] {
        let err =
            common::interior_exchange_solver_with_initial_pressure(DT_S, 25.0, 0.0, pressure_pa)
                .expect_err("invalid initial window-film pressure must fail construction");
        assert!(
            err.to_string().contains("site pressure"),
            "unexpected construction error for pressure {pressure_pa}: {err}"
        );
    }
}

#[test]
fn negative_window_zone_humidity_is_rejected_at_every_environment_entry_point() {
    let (mut solver, env, _) = common::interior_exchange_solver(DT_S, 25.0, 0.0, true, true);
    let ports = gain_ports(300.0);
    solver
        .prepare_inputs(&ports, &env)
        .expect("baseline prepare succeeds");
    let committed_snapshot = solver.snapshot_state();
    let mut negative_humidity = env.clone();
    negative_humidity.zones[0].humidity_ratio = -0.001;

    let err = solver
        .prepare_inputs(&ports, &negative_humidity)
        .expect_err("negative zone humidity must fail preparation");
    assert!(
        err.to_string().contains("humidity ratio"),
        "unexpected prepare error: {err}"
    );
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a rejected negative-humidity prepare must preserve the committed state"
    );

    let mut out = DomainUpdate::empty(THERMAL);
    let err = solver
        .integrate(&ports, &negative_humidity, &mut out)
        .expect_err("negative zone humidity must fail integration");
    assert!(
        err.to_string().contains("humidity ratio"),
        "unexpected integrate error: {err}"
    );
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a rejected negative-humidity integrate must preserve the committed state"
    );

    let err = solver
        .restore_state_with_environment(&committed_snapshot, &negative_humidity)
        .expect_err("negative zone humidity must fail environment restore");
    assert!(
        err.to_string().contains("window interior convection"),
        "unexpected restore error: {err}"
    );
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a rejected negative-humidity restore must preserve the committed state"
    );
}

#[test]
fn legacy_window_column_layout_restores_raw_capacity_and_couplings() {
    let (mut source, env, _) =
        common::interior_exchange_solver_with_ach(DT_S, 25.0, 0.0, true, true, Some(0.5));
    let ports = gain_ports(300.0);
    source
        .prepare_inputs(&ports, &env)
        .expect("prepare the source step");
    let expected = source.solve_ideal_capacity_for_target(ZONE, 21.0);
    let window_col = source.config().interior_exchange.window_surfaces[0].surface_input_col;

    for empty_pre_u in [false, true] {
        let mut legacy = source.snapshot_state();
        // The old layout had no dedicated window-glass input column and no
        // unified projection. Remove that column from every input vector and
        // shift the zone coupling back to its old index.
        legacy.last_u.clone_from(&legacy.floor_buoyancy_pre_u);
        for values in [
            &mut legacy.last_u,
            &mut legacy.non_hvac_port_input_w,
            &mut legacy.late_non_hvac_port_input_delta,
        ] {
            values.remove(window_col);
        }
        for coupling in &mut legacy.last_coupling {
            if coupling.input_col >= window_col {
                coupling.input_col -= 1;
            }
        }
        if empty_pre_u {
            legacy.floor_buoyancy_pre_u.clear();
        } else {
            legacy.floor_buoyancy_pre_u.remove(window_col);
        }

        let mut restored = source.clone();
        restored
            .validate_snapshot(&legacy)
            .expect("the legacy layout validates after migration");
        restored
            .restore_state(&legacy)
            .expect("the legacy layout restores after migration");
        let actual = restored.solve_ideal_capacity_for_target(ZONE, 21.0);

        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "empty_pre_u={empty_pre_u}: the first capacity solve must use the legacy raw \
             background and remapped coupling: restored={actual}, source={expected}"
        );
        let migrated = restored.snapshot_state();
        let current = source.snapshot_state();
        assert_eq!(migrated.floor_buoyancy_pre_u, current.floor_buoyancy_pre_u);
        assert_eq!(
            migrated.non_hvac_port_input_w,
            current.non_hvac_port_input_w
        );
        assert_eq!(
            migrated.late_non_hvac_port_input_delta,
            current.late_non_hvac_port_input_delta
        );
        assert_eq!(migrated.last_coupling, current.last_coupling);
        assert_eq!(migrated.x, current.x);
    }
}

#[test]
fn failed_resolve_restores_window_environment_for_immediate_capacity() {
    let (mut solver, mut env, _) =
        common::interior_exchange_solver_with_failing_ground(DT_S, 25.0, 0.0);
    env.weather.wind_speed_m_s = 0.0;
    env.weather.pressure_kpa = 95.0;
    env.zones[0].humidity_ratio = 0.006;
    let ports = gain_ports(300.0);
    solver
        .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
        .expect("the calm step resolves");
    let committed = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    let committed_snapshot = solver.snapshot_state();

    let mut failing_env = env.clone();
    failing_env.weather.wind_speed_m_s = 10.0;
    failing_env.weather.pressure_kpa = 85.0;
    failing_env.zones[0].humidity_ratio = 0.016;
    solver
        .resolve_new(&ports, &failing_env, Duration::from_secs_f64(DT_S))
        .expect_err("the ground advance must fail after prepare commits");

    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed resolve must restore every checkpointed field"
    );
    assert_eq!(
        solver.solve_ideal_capacity_for_target(ZONE, 21.0).to_bits(),
        committed.to_bits(),
        "a failed resolve must also restore the pre-prepare pressure and humidity"
    );
}

#[test]
fn combined_ideal_capacity_fold_lands_on_target_with_interior_exchange() {
    for (initial_c, target_c, label) in [(26.0, 21.0, "cooling"), (16.0, 23.0, "heating")] {
        let (mut solver, env, fixture) =
            common::interior_exchange_solver(DT_S, initial_c, 0.0, true, true);
        let mut ports = gain_ports(300.0);
        solver
            .prepare_inputs(&ports, &env)
            .expect("prepare succeeds");
        let capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
        assert!(
            capacity_w.is_finite(),
            "{label}: capacity must be finite, got {capacity_w}"
        );
        assert!(
            if target_c < initial_c {
                capacity_w < 0.0
            } else {
                capacity_w > 0.0
            },
            "{label}: expected a signed {label} capacity, got {capacity_w} W"
        );
        let category = if capacity_w > 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        ports.thermal[0].add(capacity_w, 0.0, 0.0, category);
        let actual_c = integrate(&mut solver, &ports, &env);
        let _ = fixture;
        assert!(
            (actual_c - target_c).abs() < 2e-9,
            "{label}: the combined longwave/window/TARP ideal-capacity fold must land on \
             target {target_c} C, got {actual_c} C (capacity {capacity_w} W)"
        );
    }
}
