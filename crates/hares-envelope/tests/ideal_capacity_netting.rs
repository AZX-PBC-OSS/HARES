//! Behavioural tests for ideal-capacity netting of environmental and non-HVAC
//! port injections across prepare, integrate, and snapshot restore boundaries.

use std::collections::HashMap;

use hares_envelope::{
    InfiltrationMethod, InteriorLwrMethod, InteriorLwrZoneConfig, InteriorSurfaceInfo,
    OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
    WindowSolarProperties,
};
use hares_types::{
    DomainUpdate, EnvironmentState, PortSlots, SurfaceIrradiance, ThermalAccumulator,
    ThermalCategory, ZoneId,
};
use nalgebra::DMatrix;

mod common;

const DT_S: f64 = 300.0;
const ZONE: ZoneId = common::ZONE;
const TARGET_C: f64 = 22.0;

fn sunlit_env() -> EnvironmentState {
    let mut env = common::floor_buoyancy_env(21.0, 18.0);
    env.time_res = chrono::Duration::milliseconds((DT_S * 1000.0) as i64);
    env.weather.solar_irradiance = vec![SurfaceIrradiance {
        surface_id: 99,
        direct_w_m2: 600.0,
        diffuse_w_m2: 150.0,
        reflected_w_m2: 50.0,
        angle_of_incidence_rad: 0.5,
    }];
    env.weather.solar_altitude_deg = 30.0;
    env.weather.solar_azimuth_deg = 180.0;
    env
}

fn sunlit_solver() -> ThermalSolver {
    let (solver, _, _) = common::floor_buoyancy_solver_with_window_column(
        DT_S,
        21.0,
        18.0,
        20.0,
        false,
        common::WindowSolarMode::SharedColumnWithoutDistribution,
        0.8,
    );
    solver
}

/// A zone + two-wall fixture whose zone sensible column carries solar,
/// ScriptF interior longwave, and non-HVAC port gains.
struct NettingFixture {
    model: StateSpaceModel,
    wiring: StateSpaceWiring,
    config: ThermalSolverConfig,
    env_dark: EnvironmentState,
}

impl NettingFixture {
    fn new() -> Self {
        let c_zone = 200_000.0_f64;
        let c_a = 500_000.0_f64;
        let c_b = 400_000.0_f64;
        let g_out = 40.0_f64;
        let g_a = 30.0_f64;
        let g_b = 20.0_f64;
        // States: 0 = zone air, 1 = wall A, 2 = wall B.
        // Inputs: 0 = outdoor, 1 = zone sensible, 2 = wall A LWR, 3 = wall B LWR.
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -(g_out + g_a + g_b) / c_zone,
                g_a / c_zone,
                g_b / c_zone,
                g_a / c_a,
                -g_a / c_a,
                0.0,
                g_b / c_b,
                0.0,
                -g_b / c_b,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            3,
            4,
            &[
                g_out / c_zone,
                1.0 / c_zone,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / c_a,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / c_b,
            ],
        );
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
            outdoor_temp_input_indices: vec![0],
            solar_input_indices: HashMap::from([(99, 1)]),
            c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
            ..Default::default()
        };
        let mut lwr_zone = InteriorLwrZoneConfig {
            zone_id: ZONE,
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 2,
                    area_m2: 12.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.90,
                    radiation_frac: 0.8,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 3,
                    area_m2: 8.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.65,
                    radiation_frac: 0.8,
                    rad_res_k_w: 175.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        lwr_zone.compute_scriptf();
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            window_properties: HashMap::from([(
                99,
                WindowSolarProperties {
                    shgc: 0.8,
                    winter_shgc: 0.7,
                    u_factor_w_m2_k: 1.8,
                    area_m2: 10.0,
                    transmittance: 0.6,
                    winter_transmittance: 0.5,
                    radiation_frac: 0.45,
                    glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.8),
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    overhang: None,
                },
            )]),
            window_zone_ids: HashMap::from([(99, ZONE)]),
            window_ids_sorted: vec![99],
            infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })],
            interior_lwr_zones: vec![lwr_zone],
            interior_lwr_method: InteriorLwrMethod::ScriptF,
            ..ThermalSolverConfig::new(ZONE)
        };
        let mut env_dark = common::design_day_env(21.0, 35.0, 18.0);
        env_dark.time_res = chrono::Duration::seconds(DT_S as i64);
        Self {
            model,
            wiring,
            config,
            env_dark,
        }
    }

    fn solver(&self) -> ThermalSolver {
        ThermalSolver::new(
            self.model.clone(),
            self.wiring.clone(),
            self.config.clone(),
            DT_S,
            &self.env_dark,
            21.0,
        )
        .expect("solver init")
    }

    fn sunny_env(&self) -> EnvironmentState {
        let mut env = self.env_dark.clone();
        env.weather.solar_irradiance = vec![SurfaceIrradiance {
            surface_id: 99,
            direct_w_m2: 600.0,
            diffuse_w_m2: 150.0,
            reflected_w_m2: 50.0,
            angle_of_incidence_rad: 0.5,
        }];
        env.weather.solar_altitude_deg = 30.0;
        env.weather.solar_azimuth_deg = 180.0;
        env
    }
}

fn base_ports(convective_w: f64, radiant_w: f64, shortwave_w: f64) -> PortSlots {
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    ports.thermal[0].add(convective_w, 0.0, 0.0, ThermalCategory::InternalGain);
    ports.thermal[0].radiant_gain_w = radiant_w;
    ports.thermal[0].shortwave_gain_w = shortwave_w;
    ports
}

fn solve_deliver_and_measure_single_zone(
    solver: &mut ThermalSolver,
    ports: &mut PortSlots,
    env: &EnvironmentState,
    out: &mut DomainUpdate,
    target_c: f64,
) -> (f64, f64) {
    let capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
    let category = if capacity_w > 0.0 {
        ThermalCategory::HvacHeating
    } else {
        ThermalCategory::HvacCooling
    };
    ports.thermal[0].add(capacity_w, 0.0, 0.0, category);
    solver.integrate(ports, env, out).unwrap();
    (capacity_w, zone_temp(out))
}

fn zone_temp(update: &DomainUpdate) -> f64 {
    update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == ZONE)
        .expect("zone must be in output")
        .1
}

/// Runs the dark warm-up step followed by the sunlit measured step, returning
/// the measured step's port slot, capacity, and achieved zone temperature.
fn warm_and_measure_sunlit(
    fixture: &NettingFixture,
    solver: &mut ThermalSolver,
    env_sunny: &EnvironmentState,
    out: &mut DomainUpdate,
) -> (PortSlots, f64, f64) {
    let mut ports = base_ports(500.0, 0.0, 0.0);
    solver.prepare_inputs(&ports, &fixture.env_dark).unwrap();
    solver.integrate(&ports, &fixture.env_dark, out).unwrap();

    solver.prepare_inputs(&ports, env_sunny).unwrap();
    let (capacity_w, actual_c) =
        solve_deliver_and_measure_single_zone(solver, &mut ports, env_sunny, out, TARGET_C);
    (ports, capacity_w, actual_c)
}

/// Advances through the sunlit measured step and the current-prepare gain
/// ramp, then commits a step with late-arriving equipment gains and prepares
/// the next step without them. Returns the prepared ports and the late ports.
fn advance_to_late_gain_prepare(
    fixture: &NettingFixture,
    solver: &mut ThermalSolver,
    env_sunny: &EnvironmentState,
    out: &mut DomainUpdate,
) -> (PortSlots, PortSlots) {
    warm_and_measure_sunlit(fixture, solver, env_sunny, out);

    let mut ramp_ports = base_ports(1000.0, 400.0, 200.0);
    solver.prepare_inputs(&ramp_ports, env_sunny).unwrap();
    let _ =
        solve_deliver_and_measure_single_zone(solver, &mut ramp_ports, env_sunny, out, TARGET_C);

    let pre_prepare_ports = base_ports(1000.0, 400.0, 200.0);
    let mut late_ports = pre_prepare_ports.clone();
    late_ports.thermal[0].add(300.0, 0.0, 0.0, ThermalCategory::InternalGain);
    late_ports.thermal[0].radiant_gain_w += 120.0;
    late_ports.thermal[0].shortwave_gain_w += 60.0;
    solver
        .prepare_inputs(&pre_prepare_ports, env_sunny)
        .unwrap();
    solver.integrate(&late_ports, env_sunny, out).unwrap();
    solver
        .prepare_inputs(&pre_prepare_ports, env_sunny)
        .unwrap();
    (pre_prepare_ports, late_ports)
}

/// Runs the direct-integrate scenario on a fresh solver: a standalone
/// integrate, the solve using that integrated background, then a prepare and
/// the solve using the prepared background. Returns the solver, the base
/// ports, and both solve outcomes `(capacity, actual)`.
fn direct_solver_after_prepared_step(
    fixture: &NettingFixture,
    env_sunny: &EnvironmentState,
    out: &mut DomainUpdate,
) -> (ThermalSolver, PortSlots, (f64, f64), (f64, f64)) {
    let pre_prepare_ports = base_ports(1000.0, 400.0, 200.0);
    let mut solver = fixture.solver();
    solver
        .integrate(&pre_prepare_ports, env_sunny, out)
        .unwrap();
    let mut standalone_ports = pre_prepare_ports.clone();
    let standalone = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut standalone_ports,
        env_sunny,
        out,
        TARGET_C,
    );
    solver
        .prepare_inputs(&pre_prepare_ports, env_sunny)
        .unwrap();
    let mut direct_ports = pre_prepare_ports.clone();
    let direct = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut direct_ports,
        env_sunny,
        out,
        TARGET_C,
    );
    (solver, pre_prepare_ports, standalone, direct)
}

/// A direct integrate after an earlier prepare must not difference new gains
/// against that stale baseline: the next prepare sees all of them itself.
fn direct_integrate_with_changed_gains(
    solver: &mut ThermalSolver,
    pre_prepare_ports: &PortSlots,
    env_sunny: &EnvironmentState,
    out: &mut DomainUpdate,
) -> (f64, f64) {
    let mut changed_ports = pre_prepare_ports.clone();
    changed_ports.thermal[0].add(250.0, 0.0, 0.0, ThermalCategory::InternalGain);
    changed_ports.thermal[0].radiant_gain_w += 90.0;
    changed_ports.thermal[0].shortwave_gain_w += 30.0;
    solver.integrate(&changed_ports, env_sunny, out).unwrap();
    solver.prepare_inputs(&changed_ports, env_sunny).unwrap();
    solve_deliver_and_measure_single_zone(solver, &mut changed_ports, env_sunny, out, TARGET_C)
}

#[test]
fn restored_prepared_snapshot_solves_identically_in_a_sunlit_zone() {
    let env = sunlit_env();
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(common::ZONE)],
        ..Default::default()
    };

    let mut live = sunlit_solver();
    live.prepare_inputs(&ports, &env).expect("prepare");
    let snapshot = live.snapshot_state();

    let mut restored = sunlit_solver();
    restored.restore_state(&snapshot).expect("restore");

    let live_capacity = live.solve_ideal_capacity_for_target(common::ZONE, 22.0);
    let restored_capacity = restored.solve_ideal_capacity_for_target(common::ZONE, 22.0);
    assert_eq!(
        restored_capacity.to_bits(),
        live_capacity.to_bits(),
        "restored prepared snapshot solve must match live: \
         live={live_capacity} W, restored={restored_capacity} W"
    );
}

#[test]
fn restored_integrated_snapshot_solves_identically_in_a_sunlit_zone() {
    let env = sunlit_env();
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(common::ZONE)],
        ..Default::default()
    };
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    let mut live = sunlit_solver();
    live.prepare_inputs(&ports, &env).expect("prepare");
    live.integrate(&ports, &env, &mut out).expect("integrate");
    let snapshot = live.snapshot_state();

    let mut restored = sunlit_solver();
    restored.restore_state(&snapshot).expect("restore");

    let live_capacity = live.solve_ideal_capacity_for_target(common::ZONE, 22.0);
    let restored_capacity = restored.solve_ideal_capacity_for_target(common::ZONE, 22.0);
    assert_eq!(
        restored_capacity.to_bits(),
        live_capacity.to_bits(),
        "restored integrated snapshot solve must match live: \
         live={live_capacity} W, restored={restored_capacity} W"
    );
}

#[test]
fn initial_unprepared_phase_and_environmental_netting_land_on_target() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    assert_eq!(
        solver.snapshot_state().input_phase,
        hares_envelope::ThermalInputPhase::Unprepared,
        "a freshly constructed solver has no committed inputs"
    );
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    let (_, capacity_w, actual_c) =
        warm_and_measure_sunlit(&fixture, &mut solver, &env_sunny, &mut out);
    assert!(capacity_w.is_finite() && capacity_w != 0.0);
    // The ScriptF interior longwave pass is a warm-started fixed-point loop
    // that legitimately advances between the prepare and integrate builds, so
    // its zone-column air fraction differs by round-off; the bound tolerates
    // that sub-millikelvin noise while any un-netted non-port injection (hundreds
    // of watts) misses the target by kelvins.
    assert!(
        (actual_c - TARGET_C).abs() < 1e-6,
        "ideal capacity must net the zero-lag solar and interior longwave zone-column \
         injection and land on target: target={TARGET_C}, actual={actual_c}, \
         capacity={capacity_w}"
    );
}

#[test]
fn current_prepare_nets_convective_radiant_and_shortwave_ramps() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    warm_and_measure_sunlit(&fixture, &mut solver, &env_sunny, &mut out);

    // A production prepare sees the current step's occupancy, radiant, and
    // shortwave gains before the ideal solve. Ramp all three on this step;
    // reusing the previous integrate's convective estimate or omitting the
    // radiant/shortwave air share leaves their extra injection in the HVAC
    // delivery and misses the target.
    let mut ramp_ports = base_ports(1000.0, 400.0, 200.0);
    solver.prepare_inputs(&ramp_ports, &env_sunny).unwrap();
    let (ramp_capacity_w, ramp_actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut ramp_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );
    assert!(ramp_capacity_w.is_finite() && ramp_capacity_w != 0.0);
    assert!(
        (ramp_actual_c - TARGET_C).abs() < 1e-6,
        "ideal capacity must net current convective, radiant, and shortwave gains: \
         target={TARGET_C}, actual={ramp_actual_c}, capacity={ramp_capacity_w}"
    );
}

#[test]
fn late_equipment_gains_are_netted_after_prepare() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (_pre_prepare_ports, mut late_ports) =
        advance_to_late_gain_prepare(&fixture, &mut solver, &env_sunny, &mut out);

    // Equipment gains (plug loads, appliances) are deposited after prepare,
    // so the solve cannot see them in the prepare build. The previous
    // integrate established the late-arrival share; the solve must net the
    // late convective, radiant, and shortwave equipment gain it will receive
    // during the step.
    let (late_capacity_w, late_actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut late_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );
    assert!(late_capacity_w.is_finite() && late_capacity_w != 0.0);
    assert!(
        (late_actual_c - TARGET_C).abs() < 1e-6,
        "ideal capacity must net convective, radiant, and shortwave equipment gains \
         deposited after prepare: target={TARGET_C}, actual={late_actual_c}, \
         capacity={late_capacity_w}"
    );
}

#[test]
fn post_integrate_hold_and_snapshot_restore_preserve_input_phase() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (pre_prepare_ports, late_ports) =
        advance_to_late_gain_prepare(&fixture, &mut solver, &env_sunny, &mut out);
    let late_without_hvac = late_ports.clone();

    let mut late_step_ports = late_ports;
    let _ = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut late_step_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );

    // The public solve also supports the window between integrate and the
    // next prepare. Its background already contains the late surface gains,
    // so adding their estimate again must not distort the hold capacity.
    let mut hold_ports = late_without_hvac;
    let (hold_capacity_w, hold_actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut hold_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );
    assert!(
        (hold_actual_c - TARGET_C).abs() < 1e-6,
        "a post-integrate solve must hold the target without counting late surface \
         gains twice: target={TARGET_C}, actual={hold_actual_c}, \
         capacity={hold_capacity_w}"
    );

    let integrated_snapshot = solver.snapshot_state();
    solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    assert_eq!(
        solver.snapshot_state().input_phase,
        hares_envelope::ThermalInputPhase::Prepared,
        "prepare must mark the step's inputs as prepared"
    );
    solver.restore_state(&integrated_snapshot).unwrap();
    assert_eq!(
        solver.snapshot_state().input_phase,
        hares_envelope::ThermalInputPhase::Integrated,
        "snapshot restore must preserve the integrated input phase"
    );
}

#[test]
fn standalone_direct_integrate_nets_gains_without_donating_late_arrivals() {
    let fixture = NettingFixture::new();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (
        _solver,
        _base_ports,
        (standalone_capacity_w, standalone_actual_c),
        (direct_capacity_w, direct_actual_c),
    ) = direct_solver_after_prepared_step(&fixture, &env_sunny, &mut out);

    assert!(
        (standalone_actual_c - TARGET_C).abs() < 1e-6,
        "a solve using a standalone integrated background must net that step's gains: \
         target={TARGET_C}, actual={standalone_actual_c}, capacity={standalone_capacity_w}"
    );
    assert!(
        (direct_actual_c - TARGET_C).abs() < 1e-6,
        "gains from a direct integrate must not become late arrivals after the next \
         prepare: target={TARGET_C}, actual={direct_actual_c}, \
         capacity={direct_capacity_w}"
    );
}

#[test]
fn direct_integrate_after_prepare_does_not_difference_stale_baseline() {
    let fixture = NettingFixture::new();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (mut solver, pre_prepare_ports, _, _) =
        direct_solver_after_prepared_step(&fixture, &env_sunny, &mut out);

    let (changed_capacity_w, changed_actual_c) =
        direct_integrate_with_changed_gains(&mut solver, &pre_prepare_ports, &env_sunny, &mut out);
    assert!(
        (changed_actual_c - TARGET_C).abs() < 1e-6,
        "a direct integrate must not carry a stale prepared baseline into the next \
         solve: target={TARGET_C}, actual={changed_actual_c}, \
         capacity={changed_capacity_w}"
    );
}

#[test]
fn failed_integrate_and_prepare_roll_back_committed_state() {
    let fixture = NettingFixture::new();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (mut solver, pre_prepare_ports, _, _) =
        direct_solver_after_prepared_step(&fixture, &env_sunny, &mut out);
    let _ =
        direct_integrate_with_changed_gains(&mut solver, &pre_prepare_ports, &env_sunny, &mut out);

    // A failed integrate must not publish its staged environmental or
    // convective shares. The next solve still uses the last committed prepare,
    // so changing the environment and injecting a non-finite equipment gain
    // must leave both the capacity and the public cycling-duty share unchanged.
    solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    let committed_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, TARGET_C);
    let committed_non_hvac_w = solver.non_hvac_zone_inputs()[&ZONE];
    let committed_snapshot = solver.snapshot_state();
    let mut non_finite_ports = pre_prepare_ports.clone();
    non_finite_ports.thermal[0].add(f64::INFINITY, 0.0, 0.0, ThermalCategory::InternalGain);
    let err = solver
        .integrate(&non_finite_ports, &fixture.env_dark, &mut out)
        .expect_err("a non-finite integrated input must fail the coupled step");
    assert!(
        err.to_string().contains("non-finite"),
        "the failure must identify the non-finite input: {err}"
    );
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed integrate must preserve the checkpointed interior LWR warm starts"
    );
    let recovered_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, TARGET_C);
    assert_eq!(
        recovered_capacity_w.to_bits(),
        committed_capacity_w.to_bits(),
        "a failed integrate must preserve the committed environmental share: \
         before={committed_capacity_w}, after={recovered_capacity_w}"
    );
    assert_eq!(
        solver.non_hvac_zone_inputs()[&ZONE].to_bits(),
        committed_non_hvac_w.to_bits(),
        "a failed integrate must preserve the committed cycling-duty share"
    );

    let mut invalid_env = fixture.env_dark.clone();
    invalid_env.weather.outdoor_temp_c = -5.0;
    invalid_env.weather.pressure_kpa = f64::NAN;
    solver
        .prepare_inputs(&pre_prepare_ports, &invalid_env)
        .expect_err("invalid air density must fail the prepare");
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed prepare must preserve the checkpointed interior LWR warm starts"
    );
}

/// The refresh is a no-op before a prepared build and when the ports carry
/// the same non-HVAC vector the prepare already committed.
#[test]
fn refresh_prepared_port_inputs_is_a_no_op_when_unprepared_or_unchanged() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let ports = base_ports(500.0, 200.0, 100.0);

    assert!(
        !solver
            .refresh_prepared_port_inputs(&ports, &env_sunny)
            .expect("an unprepared refresh is a no-op"),
        "an unprepared solver has no prepared background to refresh"
    );
    solver.prepare_inputs(&ports, &env_sunny).unwrap();
    let prepared_snapshot = solver.snapshot_state();
    assert!(
        !solver
            .refresh_prepared_port_inputs(&ports, &env_sunny)
            .expect("an unchanged refresh is a no-op"),
        "matching current ports with no late delta must not refresh"
    );
    assert_eq!(solver.snapshot_state(), prepared_snapshot);
}

/// A post-prepare refresh replaces the prepared non-HVAC background with the
/// exact current convective, radiant, and shortwave gains, lands the ideal
/// solve on target, and leaves no late-arrival delta after the integrate.
#[test]
fn refresh_prepared_port_inputs_nets_current_gains_and_clears_the_late_delta() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    warm_and_measure_sunlit(&fixture, &mut solver, &env_sunny, &mut out);

    let prepared_ports = base_ports(100.0, 50.0, 25.0);
    solver.prepare_inputs(&prepared_ports, &env_sunny).unwrap();
    let current_ports = base_ports(900.0, 350.0, 180.0);
    assert!(
        solver
            .refresh_prepared_port_inputs(&current_ports, &env_sunny)
            .expect("the refresh succeeds"),
        "changed post-prepare gains must refresh"
    );
    let mut delivery_ports = current_ports;
    let (capacity_w, actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut delivery_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );
    assert!(capacity_w.is_finite());
    assert!(
        (actual_c - TARGET_C).abs() < 1e-6,
        "the refreshed solve must net the exact current gains: target={TARGET_C}, \
         actual={actual_c}, capacity={capacity_w}"
    );
    assert!(
        solver
            .snapshot_state()
            .late_non_hvac_port_input_delta
            .iter()
            .all(|&delta| delta == 0.0),
        "the refreshed baseline must leave no late-arrival delta after integrate"
    );
}

/// A stale late-arrival delta from the previous step's equipment must be
/// cleared by the refresh even when the current ports equal the prepared
/// ones, so the ideal solve no longer predicts the dropped gain.
#[test]
fn refresh_prepared_port_inputs_clears_a_stale_late_gain_delta() {
    let fixture = NettingFixture::new();
    let mut solver = fixture.solver();
    let env_sunny = fixture.sunny_env();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let (pre_prepare_ports, _late_ports) =
        advance_to_late_gain_prepare(&fixture, &mut solver, &env_sunny, &mut out);
    assert!(
        solver
            .snapshot_state()
            .late_non_hvac_port_input_delta
            .iter()
            .any(|&delta| delta != 0.0),
        "the fixture must establish a nonzero late delta"
    );
    assert!(
        solver
            .refresh_prepared_port_inputs(&pre_prepare_ports, &env_sunny)
            .expect("the refresh succeeds"),
        "a nonzero late delta alone must trigger the refresh"
    );
    assert!(
        solver
            .snapshot_state()
            .late_non_hvac_port_input_delta
            .iter()
            .all(|&delta| delta == 0.0),
        "the refresh must clear the stale late delta"
    );
    let mut delivery_ports = pre_prepare_ports;
    let (capacity_w, actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut delivery_ports,
        &env_sunny,
        &mut out,
        TARGET_C,
    );
    assert!(capacity_w.is_finite());
    assert!(
        (actual_c - TARGET_C).abs() < 1e-6,
        "the refreshed solve must not predict the dropped late gain: target={TARGET_C}, \
         actual={actual_c}, capacity={capacity_w}"
    );
}
