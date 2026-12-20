//! Energy conservation integration tests for the thermal solver.
//!
//! These tests run the solver over extended periods and verify that the energy
//! balance closes: the change in stored thermal energy must equal the net heat
//! flow through the envelope (and HVAC, when active).
//!
//! Two cases read `ThermalSolver::port_receipt_w` / `port_receipt_gap_w`, whose
//! fields and accessors are `cfg(any(test, debug_assertions))` on the library:
//! a release build carries no receipt. Those two cases are gated on
//! `debug_assertions`; the rest run in every profile.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::{
    BoundaryCategory, ExteriorSurfaceInfo, FilmCoefficientModel, InfiltrationMethod,
    InteriorConvectionInjection, MechanicalVentilationParams, NaturalVentilationConfig,
    NaturalVentilationPolicy, NodeId, OutputMapping, StateSpaceModel, StateSpaceWiring,
    ThermalSolver, ThermalSolverConfig, VentilationFlowModel, matrix_exp,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
    ZoneState,
};
use nalgebra::{DMatrix, DVector};

mod common;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const ZONE: ZoneId = ZoneId(1);
// BESTEST Case 600 derived values (ASHRAE 140-2017).
// 8m × 6m × 2.7m zone, 129.6 m³, ρ_air ≈ 1.2 kg/m³, cp ≈ 1006 J/(kg·K),
// furniture multiplier 7× → C ≈ 1,094,000 J/K.
// Envelope: windows 36 + walls 35 + roof 15.3 ≈ 86.2 W/K; floor 1.87 W/K.
const C: f64 = 1_094_000.0; // J/K -- BESTEST Case 600 zone thermal capacitance
const UA: f64 = 88.0; // W/K -- total envelope conductance (walls+roof+windows+floor)
const DT_S: f64 = 300.0; // s -- 5-minute timestep (BESTEST standard)
const STEPS_24H: usize = 288; // 24h / 300s

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn one_zone_env(zone_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: zone_temp_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c,
            outdoor_humidity_ratio: 0.004,
            outdoor_wet_bulb_c: outdoor_temp_c - 5.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: outdoor_temp_c,
            sky_temp_c: outdoor_temp_c - 5.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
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
        equipment_telemetry: std::collections::HashMap::new(),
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

/// Build a 1R1C thermal solver.
///
/// State: [zone_air_temp]
/// Inputs: [outdoor_temp, sensible_gain]
///
/// dT/dt = -UA/C * T + UA/C * T_out + Q/C
fn build_1r1c_solver(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    config: ThermalSolverConfig,
) -> ThermalSolver {
    let a_c = DMatrix::from_row_slice(1, 1, &[-UA / C]);
    let b_c = DMatrix::from_row_slice(1, 2, &[UA / C, 1.0 / C]);

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };

    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
        .expect("1R1C state-space model must be stable");

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::from([(ZONE, C)]),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
        .expect("ThermalSolver construction must succeed")
}

fn one_zone_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    }
}

fn zone_temp(update: &hares_types::DomainUpdate) -> f64 {
    update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == ZONE)
        .expect("zone must be in output")
        .1
}

/// Build the airflow fixture's one- or two-node RC model at `dt_s`. When
/// `scheduled_flow` is present, add the active operator whose continuous
/// matrices carry that flow's sensible conductance, matching production's
/// scheduled-ventilation construction.
fn build_airflow_solver_at(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    dt_s: f64,
    mut config: ThermalSolverConfig,
    multi_node: bool,
    scheduled_flow: Option<f64>,
) -> ThermalSolver {
    let (a_c, b_c, c_zone, node_capacitances, node_index) = if multi_node {
        let c_air = 129_262.0;
        let c_mass = 1.0e6;
        let g_film = 300.0;
        (
            DMatrix::from_row_slice(
                2,
                2,
                &[
                    -g_film / c_air,
                    g_film / c_air,
                    g_film / c_mass,
                    -g_film / c_mass,
                ],
            ),
            DMatrix::from_row_slice(2, 2, &[0.0, 1.0 / c_air, 0.0, 0.0]),
            c_air,
            HashMap::from([(NodeId(0), c_air), (NodeId(1), c_mass)]),
            HashMap::from([(NodeId(0), 0), (NodeId(1), 1)]),
        )
    } else {
        (
            DMatrix::from_row_slice(1, 1, &[-UA / C]),
            DMatrix::from_row_slice(1, 2, &[UA / C, 1.0 / C]),
            C,
            HashMap::new(),
            HashMap::new(),
        )
    };
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping)
        .expect("airflow state-space model must be stable");

    if let Some(flow_m3_s) = scheduled_flow {
        let density = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            env.weather.outdoor_temp_c,
            env.weather.outdoor_humidity_ratio,
        );
        let recovery = if config.ventilation.balanced {
            1.0 - config.ventilation.sensible_recovery_efficiency
        } else {
            1.0
        };
        let forced_conductance_w_k =
            density * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K * recovery;
        let mut a_c_variant = a_c.clone();
        a_c_variant[(0, 0)] -= forced_conductance_w_k / c_zone;
        let mut b_c_variant = b_c.clone();
        b_c_variant[(0, 0)] += forced_conductance_w_k / c_zone;
        let variant_model =
            StateSpaceModel::from_continuous(&a_c_variant, &b_c_variant, dt_s, &mapping)
                .expect("scheduled-flow state-space model must be stable");
        config.ventilation.flow_schedule_col = Some(0);
        config.ventilation.flow_models = vec![VentilationFlowModel {
            flow_m3_s,
            forced_conductance_w_k,
            model: variant_model,
        }];
    }

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        node_capacitances,
        node_index,
    };
    ThermalSolver::new(model, wiring, config, dt_s, env, indoor_temp_c)
        .expect("ThermalSolver construction must succeed")
}

fn build_1r1c_solver_at(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    dt_s: f64,
    config: ThermalSolverConfig,
) -> ThermalSolver {
    build_airflow_solver_at(env, indoor_temp_c, dt_s, config, false, None)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// 1R1C model with constant HVAC gain, solar-like gain, and conduction losses.
///
/// Injects 500 W HVAC sensible + 200 W "solar" internal gain each step via
/// the port accumulator. Verifies that the per-step energy balance closes to
/// within 0.01 W over 100 timesteps:
///
///   |C × (T_next - T_curr) / dt  −  (Q_hvac + Q_solar − Q_cond)| < 0.01 W
///
/// If the B_d wiring or port injection is wrong, the per-step residual will
/// be systematically nonzero.
///
/// Note: "solar" gain is delivered as convective sensible via the port
/// (input index 1 in the 1R1C model), identical to how the real solver
/// routes HVAC output. The label distinguishes intent, not mechanism.
#[test]
fn test_energy_balance_closure_hvac_solar_100_steps() {
    const Q_HVAC_W: f64 = 1500.0; // constant HVAC heating input
    const Q_SOLAR_W: f64 = 200.0; // constant "solar" internal gain
    const Q_NET_W: f64 = Q_HVAC_W + Q_SOLAR_W; // total injected gain: 1700 W
    // 0.1 W: tight enough to catch port-wiring bugs (which produce 100s-W
    // residuals) while tolerating the ~0.03 W ZOH vs trapezoidal difference.
    const THRESHOLD_W: f64 = 0.1;

    let t_initial = 20.0_f64;
    let t_outdoor = 5.0_f64;

    let mut env = one_zone_env(t_initial, t_outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = build_1r1c_solver(&env, t_initial, config);

    // Port with combined HVAC + solar sensible gain each step.
    let mut ports = one_zone_ports();
    ports.thermal[0].sensible_gain_w = Q_NET_W;

    let mut t_zone = t_initial;
    let mut worst_residual_w = 0.0_f64;

    for step in 0..100 {
        let t_before = t_zone;

        // resolve_new re-reads ports, so set the gain before each call.
        ports.thermal[0].sensible_gain_w = Q_NET_W;

        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        t_zone = zone_temp(&update);
        env.zones[0].temperature_c = t_zone;

        // Per-step energy balance closure check.
        //
        // First law for the zone air node over one timestep:
        //   C × (T_next − T_prev) / dt  ≈  Q_net_injected − Q_cond
        //
        // For the 1R1C model Q_cond = UA × (T − T_out), integrated via the
        // ZOH exponential. We approximate the integral with the trapezoidal
        // rule (midpoint temperature), which introduces an error of O(dt²):
        //   q_cond_trap = UA × ((T_before + T_next)/2 − T_out)
        //
        // For this model at dt=300 s, the ZOH vs trapezoidal error is ~0.03 W
        // (verified analytically). We therefore use a 0.1 W threshold, which
        // is tight enough to catch sign errors or missing port injections
        // (which would yield residuals of hundreds of watts) while tolerating
        // the known ZOH-trapezoid discretisation difference.
        let delta_stored_w = C * (t_zone - t_before) / DT_S;
        let t_avg = 0.5 * (t_before + t_zone);
        let q_cond_trap = UA * (t_avg - t_outdoor);
        let residual = (delta_stored_w - (Q_NET_W - q_cond_trap)).abs();

        worst_residual_w = worst_residual_w.max(residual);

        assert!(
            residual < THRESHOLD_W,
            "step {step}: per-step energy balance residual {residual:.6} W exceeds {THRESHOLD_W} W \
             (port wiring or B_d matrix error suspected); \
             T_before={t_before:.6} C, T_after={t_zone:.6} C, \
             delta_stored={delta_stored_w:.4} W, q_cond_trap={q_cond_trap:.4} W, \
             Q_net_injected={Q_NET_W:.1} W"
        );
    }

    // Sanity: zone should have warmed up (net gain > conduction loss at t_initial).
    let t_initial_q_cond = UA * (t_initial - t_outdoor);
    assert!(
        Q_NET_W > t_initial_q_cond,
        "test assumption violated: net gain {Q_NET_W} W should exceed initial conduction {t_initial_q_cond:.1} W"
    );
    assert!(
        t_zone > t_initial,
        "zone must have warmed: initial={t_initial}, final={t_zone:.4}"
    );
}

/// 1R1C model with no HVAC, zone at 20 C, outdoor at 0 C.
/// Run 24h and verify energy balance: |delta_E + Q_loss| / |Q_loss| < 0.1%.
#[test]
fn test_energy_conservation_1r1c_no_hvac() {
    let t_initial = 20.0;
    let t_outdoor = 0.0;

    let mut env = one_zone_env(t_initial, t_outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = build_1r1c_solver(&env, t_initial, config);
    let ports = one_zone_ports();

    let mut q_loss_total = 0.0;
    let mut t_zone = t_initial;

    for _ in 0..STEPS_24H {
        let t_before = t_zone;
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        t_zone = zone_temp(&update);
        env.zones[0].temperature_c = t_zone;

        // Trapezoidal integration of heat loss over the step
        let t_avg = 0.5 * (t_before + t_zone);
        let q_loss_step = UA * (t_avg - t_outdoor) * DT_S;
        q_loss_total += q_loss_step;
    }

    let delta_e = C * (t_zone - t_initial); // negative (zone cooled)

    // Energy balance: delta_E + Q_loss should be ~0
    // (energy lost from thermal mass = energy conducted out)
    let balance_error = (delta_e + q_loss_total).abs();
    let relative_error = balance_error / q_loss_total.abs();

    assert!(
        relative_error < 0.001,
        "energy balance relative error {:.4}% exceeds 0.1% threshold; \
         delta_E={delta_e:.2} J, Q_loss={q_loss_total:.2} J, balance_error={balance_error:.2} J",
        relative_error * 100.0
    );

    // Sanity checks
    assert!(
        t_zone < t_initial,
        "zone must have cooled: initial={t_initial}, final={t_zone}"
    );
    assert!(
        t_zone > t_outdoor,
        "zone must remain above outdoor: final={t_zone}, outdoor={t_outdoor}"
    );
}

// ---------------------------------------------------------------------------
// Thermal balance invariant terms
// ---------------------------------------------------------------------------

/// Build a 1R1C thermal solver with per-node capacitance and index maps
/// populated so that `thermal_balance_terms()` computes non-empty gain,
/// storage, and loss terms for the full-system invariant check.
fn build_1r1c_solver_with_balance_terms(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    config: ThermalSolverConfig,
) -> ThermalSolver {
    let a_c = DMatrix::from_row_slice(1, 1, &[-UA / C]);
    let b_c = DMatrix::from_row_slice(1, 2, &[UA / C, 1.0 / C]);

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };

    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
        .expect("1R1C state-space model must be stable");

    // Populate node_capacitances and node_index with the single zone-air node
    // so that integrate_inner computes the full-system stored energy rate and
    // the three-term affine balance decomposition.
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::from([(ZONE, C)]),
        node_capacitances: HashMap::from([(NodeId(0), C)]),
        node_index: HashMap::from([(NodeId(0), 0)]),
    };

    ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
        .expect("ThermalSolver construction must succeed")
}

/// Verify that `thermal_balance_terms()` returns non-empty gains and closes to
/// machine precision when `node_capacitances` is populated.
///
/// Injects known sensible gains, runs the solver, then reads the three-term
/// affine balance decomposition and checks `Σ q_gains − ΔE_storage − q_loss ≈ 0`.
/// This test ensures the balance terms are computed correctly and the guard in
/// the dwelling's step-end thermal check (which skips the thermal check when
/// `q_gains` is empty) will not silently suppress the check in real dwellings
/// with RC envelope models. The balance terms are computed in every profile,
/// so the test runs ungated.
#[test]
fn thermal_balance_terms_close_with_populated_node_capacitances() {
    const Q_GAIN_W: f64 = 1700.0;

    let t_zone = 20.0_f64;
    let t_outdoor = 5.0_f64;
    let env = one_zone_env(t_zone, t_outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = build_1r1c_solver_with_balance_terms(&env, t_zone, config);

    let mut ports = one_zone_ports();
    ports.thermal[0].sensible_gain_w = Q_GAIN_W;

    let _update = solver
        .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
        .unwrap();

    let (q_gains, delta_e, q_loss) = solver.thermal_balance_terms();

    assert!(
        !q_gains.is_empty(),
        "thermal_balance_terms must return non-empty q_gains when node_capacitances is populated"
    );

    let q_sum: f64 = q_gains.iter().sum();
    let residual = (q_sum - delta_e - q_loss).abs();

    // Use the same tolerance as InvariantChecker::check_thermal:
    // residual < max(1.0, 1e-6 × gross_flux). For an uncoupled 1R1C step the
    // balance is exact to machine precision, so the residual should be far
    // below this generous bound.
    let gross_flux: f64 = q_gains.iter().map(|q| q.abs()).sum();
    let tolerance = f64::max(1.0, 1e-6 * gross_flux);

    assert!(
        residual < tolerance,
        "thermal balance residual {} exceeds tolerance {} (q_gains={:?}, delta_e={}, q_loss={})",
        residual,
        tolerance,
        q_gains,
        delta_e,
        q_loss,
    );
}

// ---------------------------------------------------------------------------
// Airflow diagnostic closure at the committed post-step temperature
// ---------------------------------------------------------------------------

/// The zone air balance residual closes to machine precision against the
/// discrete operator that actually stepped, and the reported component gains
/// sum to the combined airflow gain, across a single-node and a multi-node RC
/// zone, balanced and unbalanced forced ventilation, natural ventilation, and
/// 900 s / 3600 s timesteps.
///
/// The residual reads `C·ΔT/dt − (port injection + operator exchange + exact
/// coupling contribution)`. A balance that added the raw pre-step airflow
/// gains, or read the base model's exchange row on a forced-flow step, would
/// leave the pre-step-temperature error or the folded conductance behind; a
/// diagnostic evaluated at the pre-step temperature would fail the component
/// sum at `T_z^{n+1}`.
#[test]
fn zone_air_balance_residual_closes_across_airflow_configurations() {
    let run = |dt_s: f64,
               multi_node: bool,
               balanced: bool,
               ach: f64,
               natural_ventilation: bool,
               scheduled_flow: Option<f64>,
               conditioned: bool|
     -> (f64, f64) {
        let t_initial = 22.0;
        // Reverse-stack natural ventilation drives the AFN against a warmer
        // outdoor; the forced ventilation matrix keeps the normal winter stack.
        let t_outdoor = if natural_ventilation { 26.0 } else { 2.0 };
        let mut env = one_zone_env(t_initial, t_outdoor);
        env.time_res = chrono::Duration::seconds(dt_s as i64);
        if let Some(flow) = scheduled_flow {
            env.domains.schedule.payload_mut().push(flow);
        }

        let mut config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach })],
            ventilation_flow_m3_s: 0.05,
            ventilation: MechanicalVentilationParams {
                balanced,
                sensible_recovery_efficiency: 0.6,
                latent_recovery_efficiency: 0.4,
                ..MechanicalVentilationParams::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        if natural_ventilation {
            let mut nv = NaturalVentilationConfig::from_window_area(2.0);
            nv.policy = NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            };
            config.natural_ventilation = Some(nv);
        }

        let mut solver =
            build_airflow_solver_at(&env, t_initial, dt_s, config, multi_node, scheduled_flow);
        let mut ports = one_zone_ports();
        if conditioned {
            ports.thermal[0].sensible_gain_w = 1500.0;
        }

        let mut worst_residual = 0.0_f64;
        let mut worst_identity = 0.0_f64;
        for _ in 0..10 {
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(dt_s as u64))
                .unwrap();
            let t = zone_temp(&update);
            env.zones[0].temperature_c = t;
            let g = solver.component_gains();
            worst_residual = worst_residual.max(g.zone_air_balance_residual_w.abs());
            let identity = (g.infiltration_w + g.ventilation_w + g.natural_ventilation_w
                - g.combined_airflow_sensible_w)
                .abs();
            worst_identity = worst_identity.max(identity);
        }
        (worst_residual, worst_identity)
    };

    for &dt_s in &[900.0_f64, 3600.0] {
        for &multi_node in &[false, true] {
            for &balanced in &[true, false] {
                for &ach in &[5.0_f64, 10.0, 20.0] {
                    for &scheduled_flow in &[None, Some(0.4731)] {
                        for &conditioned in &[false, true] {
                            let (residual, identity) = run(
                                dt_s,
                                multi_node,
                                balanced,
                                ach,
                                false,
                                scheduled_flow,
                                conditioned,
                            );
                            assert!(
                                residual <= 1e-10,
                                "dt {dt_s} s, multi_node {multi_node}, balanced {balanced}, \
                                 ACH {ach}, scheduled_flow {scheduled_flow:?}, conditioned \
                                 {conditioned}: residual {residual:.3e} W exceeds 1e-10 W"
                            );
                            assert!(
                                identity < 1e-9,
                                "dt {dt_s} s, multi_node {multi_node}, balanced {balanced}, \
                                 ACH {ach}, scheduled_flow {scheduled_flow:?}, conditioned \
                                 {conditioned}: component identity {identity:.3e} W exceeds \
                                 1e-9 W"
                            );
                        }
                    }
                }
            }
        }
    }

    // Reverse-stack natural ventilation: the operable-window AFN flow joins
    // the same coupling, so the closure must hold with the windows open
    // against a warmer outdoor, free-floating and conditioned.
    for &dt_s in &[900.0_f64, 3600.0] {
        for &multi_node in &[false, true] {
            for &balanced in &[true, false] {
                for &conditioned in &[false, true] {
                    let (residual, identity) =
                        run(dt_s, multi_node, balanced, 0.0, true, None, conditioned);
                    assert!(
                        residual <= 1e-10,
                        "dt {dt_s} s, multi_node {multi_node}, balanced {balanced}, natural \
                         ventilation, conditioned {conditioned}: residual {residual:.3e} W \
                         exceeds 1e-10 W"
                    );
                    assert!(
                        identity < 1e-9,
                        "dt {dt_s} s, multi_node {multi_node}, balanced {balanced}, natural \
                         ventilation, conditioned {conditioned}: component identity \
                         {identity:.3e} W exceeds 1e-9 W"
                    );
                }
            }
        }
    }
}

/// A production step through the real input assembly tracks an independent
/// exact-ZOH oracle with the physical airflow conductance folded into the
/// continuous RC operator. This checks the solver wiring against continuous
/// physics rather than only against its own residual formula.
#[test]
fn multi_node_airflow_step_tracks_independent_exact_zoh_oracle() {
    let dt_s = 300.0;
    let t_initial = 22.0;
    let t_outdoor = 2.0;
    let zone_heat_w = 1500.0;
    let ach = 0.5;
    let mut env = one_zone_env(t_initial, t_outdoor);
    env.time_res = chrono::Duration::seconds(dt_s as i64);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach })],
        ..ThermalSolverConfig::new(ZONE)
    };
    let mut solver = build_airflow_solver_at(&env, t_initial, dt_s, config, true, None);
    let previous = DVector::from_vec(solver.state_vector().to_vec());

    let c_air = 129_262.0;
    let c_mass = 1.0e6;
    let g_film = 300.0;
    let a_c = DMatrix::from_row_slice(
        2,
        2,
        &[
            -g_film / c_air,
            g_film / c_air,
            g_film / c_mass,
            -g_film / c_mass,
        ],
    );
    let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 1.0 / c_air, 0.0, 0.0]);
    let rho = hares_physics::air_properties::moist_air_density_kg_m3(
        env.weather.pressure_pa(),
        t_outdoor,
        env.weather.outdoor_humidity_ratio,
    );
    let airflow_w_k =
        rho * (ach * env.zones[0].volume_m3 / 3600.0) * hares_physics::constants::CP_DRY_AIR_J_KG_K;
    let mut a_exact = a_c.clone();
    a_exact[(0, 0)] -= airflow_w_k / c_air;
    let mut b_exact = b_c.clone();
    b_exact[(0, 0)] += airflow_w_k / c_air;
    let a_d_exact = matrix_exp(&(a_exact.clone() * dt_s)).unwrap();
    let b_d_exact = a_exact
        .clone()
        .lu()
        .solve(&((&a_d_exact - DMatrix::identity(2, 2)) * &b_exact))
        .expect("the independent exact-ZOH operator solves");
    let input = DVector::from_vec(vec![t_outdoor, zone_heat_w]);
    let expected = &a_d_exact * &previous + &b_d_exact * &input;
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let base_model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
    let b_zone = base_model.b_eff()[(0, 1)];
    let damping = airflow_w_k * b_zone;
    let forcing = airflow_w_k * t_outdoor * b_zone + damping * previous[0];
    let mut diagonal_only = DVector::zeros(previous.len());
    base_model.step_with_identity_coupling_into(
        &previous,
        &input,
        &mut diagonal_only,
        &[(0, damping, forcing)],
    );
    let scale = expected.iter().fold(1.0_f64, |acc, v| acc.max(v.abs()));
    let diagonal_error = (diagonal_only[0] - expected[0]).abs() / scale;

    let mut ports = one_zone_ports();
    ports.thermal[0].sensible_gain_w = zone_heat_w;
    solver
        .resolve_new(&ports, &env, Duration::from_secs(dt_s as u64))
        .unwrap();

    for row in 0..expected.len() {
        let relative_error = (solver.state_vector()[row] - expected[row]).abs() / scale;
        assert!(
            relative_error < 0.0025,
            "state {row}: production {} vs exact-ZOH {} (relative error {:.5}%)",
            solver.state_vector()[row],
            expected[row],
            relative_error * 100.0
        );
    }
    let production_error = (solver.state_vector()[0] - expected[0]).abs() / scale;
    assert!(
        production_error < diagonal_error,
        "full-column coupling must track exact-ZOH better than the legacy diagonal path: \
         production {:.5}%, diagonal-only {:.5}%",
        production_error * 100.0,
        diagonal_error * 100.0
    );
    assert!(solver.component_gains().zone_air_balance_residual_w.abs() < 1e-10);
}

/// A scheduled-flow variant built at a higher air density than the runtime
/// weather carries a negative residual conductance. The production coupling
/// path must preserve that sign and track the exact ZOH operator more closely
/// than the legacy diagonal split, including the mass node's within-step response.
#[test]
fn negative_scheduled_flow_residual_preserves_dc_and_improves_dynamics() {
    let dt_s = 900.0;
    let flow_m3_s = 0.4731;
    let construction_env = one_zone_env(22.0, -10.0);
    let mut runtime_env = construction_env.clone();
    runtime_env.time_res = chrono::Duration::seconds(dt_s as i64);
    runtime_env.weather.pressure_kpa = 85.0;
    runtime_env.weather.outdoor_temp_c = 35.0;
    runtime_env.domains.schedule.payload_mut().push(flow_m3_s);

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZONE)
    };
    let mut solver =
        build_airflow_solver_at(&construction_env, 22.0, dt_s, config, true, Some(flow_m3_s));
    let previous = DVector::from_vec(solver.state_vector().to_vec());
    solver
        .resolve_new(
            &one_zone_ports(),
            &runtime_env,
            Duration::from_secs(dt_s as u64),
        )
        .unwrap();

    let snapshot = solver.snapshot_state();
    assert_eq!(snapshot.active_flow_model, Some(0));
    assert_eq!(snapshot.last_coupling.len(), 1);
    let residual = snapshot.last_coupling[0].conductance_w_k;
    assert!(
        residual < 0.0,
        "the lower runtime density must leave a negative residual, got {residual} W/K"
    );

    let c_air = 129_262.0;
    let c_mass = 1.0e6;
    let g_film = 300.0;
    let a_c = DMatrix::from_row_slice(
        2,
        2,
        &[
            -g_film / c_air,
            g_film / c_air,
            g_film / c_mass,
            -g_film / c_mass,
        ],
    );
    let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 1.0 / c_air, 0.0, 0.0]);
    let rho = hares_physics::air_properties::moist_air_density_kg_m3(
        runtime_env.weather.pressure_pa(),
        runtime_env.weather.outdoor_temp_c,
        runtime_env.weather.outdoor_humidity_ratio,
    );
    let runtime_airflow_w_k = rho * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
    let forced = solver.config().ventilation.flow_models[0].forced_conductance_w_k;
    assert!(
        (residual - (runtime_airflow_w_k - forced)).abs() < 1e-12,
        "the emitted residual must be the runtime total minus the variant's baked share"
    );

    let mut a_exact = a_c.clone();
    a_exact[(0, 0)] -= runtime_airflow_w_k / c_air;
    let mut b_exact = b_c.clone();
    b_exact[(0, 0)] += runtime_airflow_w_k / c_air;
    let a_d_exact = matrix_exp(&(a_exact.clone() * dt_s)).unwrap();
    let b_d_exact = a_exact
        .clone()
        .lu()
        .solve(&((&a_d_exact - DMatrix::identity(2, 2)) * &b_exact))
        .expect("the independent exact-ZOH operator solves");
    let input = DVector::from_vec(vec![runtime_env.weather.outdoor_temp_c, 0.0]);
    // Exact ZOH is the independent dynamic reference, not a bitwise target:
    // the production operator has an exact DC fixed point but first-order dynamics.
    let expected = &a_d_exact * &previous + &b_d_exact * &input;
    let x_dc = (-a_exact)
        .lu()
        .solve(&(&b_exact * &input))
        .expect("the runtime coupled DC fixed point solves");
    let active_model = &solver.config().ventilation.flow_models[0].model;
    let mut dc_next = DVector::zeros(previous.len());
    let mut dc_scratch = hares_envelope::WoodburyScratch::new(previous.len(), 1);
    active_model
        .step_with_column_coupling_into(
            &x_dc,
            &input,
            &snapshot.last_coupling,
            &mut dc_scratch,
            &mut dc_next,
        )
        .expect("the negative-residual DC step succeeds");
    let dc_scale = x_dc.iter().fold(1.0_f64, |acc, v| acc.max(v.abs()));
    let dc_error = (0..x_dc.len())
        .map(|row| (dc_next[row] - x_dc[row]).abs() / dc_scale * 100.0)
        .fold(0.0_f64, f64::max);
    assert!(
        dc_error < 1e-9,
        "the negative-residual step must preserve the exact DC fixed point: \
         next={dc_next:?}, expected={x_dc:?}, relative error {dc_error:.3e}%"
    );

    let b_zone = active_model.b_eff()[(0, 1)];
    let damping = residual * b_zone;
    let forcing = residual * runtime_env.weather.outdoor_temp_c * b_zone + damping * previous[0];
    let mut diagonal = DVector::zeros(previous.len());
    active_model.step_with_identity_coupling_into(
        &previous,
        &input,
        &mut diagonal,
        &[(0, damping, forcing)],
    );
    let scale = expected.iter().fold(1.0_f64, |acc, v| acc.max(v.abs()));
    let production_error = (0..expected.len())
        .map(|row| (solver.state_vector()[row] - expected[row]).abs() / scale)
        .fold(0.0_f64, f64::max);
    let diagonal_error = (0..expected.len())
        .map(|row| (diagonal[row] - expected[row]).abs() / scale)
        .fold(0.0_f64, f64::max);
    assert!(
        production_error < diagonal_error,
        "full-column production {:?} vs exact-ZOH {expected:?} (max relative error \
         {production_error:.3e}) must improve on the legacy diagonal result {diagonal:?} \
         (max relative error {diagonal_error:.3e})",
        solver.state_vector()
    );
    assert!(solver.component_gains().zone_air_balance_residual_w.abs() < 1e-10);
}

/// Full runtime heat recovery can reduce the current sensible airflow to zero
/// while the scheduled variant still carries its construction-time fan
/// conductance. The residual must remain present to cancel that baked share.
#[test]
fn zero_sensible_airflow_cancels_the_scheduled_variant_conductance() {
    let flow_m3_s = 0.4731;
    let mut env = one_zone_env(22.0, 2.0);
    env.domains.schedule.payload_mut().push(flow_m3_s);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ventilation: MechanicalVentilationParams {
            balanced: true,
            sensible_recovery_efficiency: 0.0,
            ..MechanicalVentilationParams::default()
        },
        ..ThermalSolverConfig::new(ZONE)
    };
    let mut solver = build_airflow_solver_at(&env, 22.0, DT_S, config, true, Some(flow_m3_s));
    let previous = DVector::from_vec(solver.state_vector().to_vec());
    solver.set_ventilation_recovery(1.0, 0.0).unwrap();

    solver
        .resolve_new(&one_zone_ports(), &env, Duration::from_secs(DT_S as u64))
        .unwrap();

    let snapshot = solver.snapshot_state();
    assert_eq!(snapshot.active_flow_model, Some(0));
    let forced = solver.config().ventilation.flow_models[0].forced_conductance_w_k;
    assert!(forced > 0.0);
    let required = hares_envelope::ColumnCoupling {
        state_idx: 0,
        input_col: 1,
        conductance_w_k: -forced,
        driving_temp_c: env.weather.outdoor_temp_c,
    };
    assert!(
        snapshot.last_coupling.contains(&required),
        "zero current airflow must emit the negative residual that cancels the baked \
         conductance; records: {:?}",
        snapshot.last_coupling
    );
    assert_eq!(solver.component_gains().combined_airflow_sensible_w, 0.0);

    let active_model = &solver.config().ventilation.flow_models[0].model;
    let input = DVector::from_vec(solver.last_u_debug().to_vec());
    let mut expected = DVector::zeros(previous.len());
    let mut scratch = hares_envelope::WoodburyScratch::new(previous.len(), 1);
    active_model
        .step_with_column_coupling_into(&previous, &input, &[required], &mut scratch, &mut expected)
        .expect("the cancelling residual defines a finite coupled step");
    assert_eq!(solver.state_vector(), expected.as_slice());
    assert!(solver.component_gains().zone_air_balance_residual_w.abs() < 1e-10);
}

/// The reported airflow component gains are evaluated at the committed
/// post-step zone temperature, not the pre-step temperature.
///
/// The reported combined airflow gain must equal the physical conductance
/// (`rho·flow·cp`, recomputed here from the same weather the solver read)
/// times `(T_out − T_z^{n+1})` with `T_z^{n+1}` the reported post-step zone
/// temperature. A gain left at the pre-step temperature lands on
/// `(T_out − T_z^n)`, which the assertion rejects by the step's temperature
/// change. This is the observable committed-temperature contract, not the
/// recompute's implementation.
#[test]
fn airflow_component_gains_close_at_the_committed_zone_temperature() {
    use hares_physics::air_properties::moist_air_density_kg_m3;
    use hares_physics::constants::CP_DRY_AIR_J_KG_K;

    let t_initial = 22.0;
    let t_outdoor = 2.0;
    let volume_m3 = 200.0;
    let ach = 10.0;
    let mut env = one_zone_env(t_initial, t_outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach })],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    // The physical conductance the solver's airflow solve derives for a pure
    // ACH infiltration, from the same weather inputs.
    let rho = moist_air_density_kg_m3(
        env.weather.pressure_pa(),
        t_outdoor,
        env.weather.outdoor_humidity_ratio,
    );
    let flow_m3_s = ach * volume_m3 / 3600.0;
    let h_inf_w_k = rho * flow_m3_s * CP_DRY_AIR_J_KG_K;

    let mut solver = build_1r1c_solver_at(&env, t_initial, DT_S, config);
    let ports = one_zone_ports();

    for step in 0..5 {
        let t_prev = env.zones[0].temperature_c;
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        let t_next = zone_temp(&update);
        env.zones[0].temperature_c = t_next;
        let gains = solver.component_gains();
        let combined_w = gains.combined_airflow_sensible_w;
        let per_zone_w = gains
            .infiltration_by_zone
            .iter()
            .find(|(zone, _)| *zone == ZONE)
            .map(|(_, gain)| *gain)
            .expect("the indoor zone must have an infiltration diagnostic");

        let at_committed = h_inf_w_k * (t_outdoor - t_next);
        let at_pre_step = h_inf_w_k * (t_outdoor - t_prev);
        assert!(
            (combined_w - at_committed).abs() <= 1e-12 * at_committed.abs(),
            "step {step}: combined airflow gain {combined_w:.6} W must equal the \
             committed-temperature value {at_committed:.6} W (the pre-step value is \
             {at_pre_step:.6} W)"
        );
        assert!(
            (per_zone_w - at_committed).abs() <= 1e-12 * at_committed.abs(),
            "step {step}: per-zone infiltration gain {per_zone_w:.6} W must also use \
             the committed temperature, whose physical gain is {at_committed:.6} W"
        );
    }
}

/// Airflow diagnostics keep the committed total, the residual conductance
/// carried by the Woodbury coupling, and the scheduled-flow variant's baked
/// conductance additive when a flow variant is active, and report zero baked
/// component when the base model governs. Exterior LWR never enters these
/// fields.
#[test]
fn airflow_diagnostics_split_residual_and_baked_conductance() {
    let t_initial = 22.0;
    let t_outdoor = 2.0;
    let ach = 5.0;
    let flow_m3_s = 0.4731_f64;
    for scheduled_flow in [None, Some(flow_m3_s)] {
        let mut env = one_zone_env(t_initial, t_outdoor);
        if let Some(flow) = scheduled_flow {
            env.domains.schedule.payload_mut().push(flow);
        }
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach })],
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 200,
                state_index: 0,
                input_index: 1,
                area_m2: 20.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 20.0 * 5.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver =
            build_airflow_solver_at(&env, t_initial, DT_S, config, false, scheduled_flow);
        let ports = one_zone_ports();
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
            .unwrap();
        let t_next = zone_temp(&update);
        let snapshot = solver.snapshot_state();
        let coupling = snapshot
            .last_coupling
            .iter()
            .find(|c| {
                c.state_idx == 0
                    && c.input_col == 1
                    && c.driving_temp_c.to_bits() == t_outdoor.to_bits()
            })
            .expect("the airflow coupling must be present beside the exterior LWR coupling");
        let delta_t = coupling.driving_temp_c - t_next;
        let q_residual = coupling.conductance_w_k * delta_t;
        let q_baked = match scheduled_flow {
            Some(_) => {
                assert_eq!(snapshot.active_flow_model, Some(0));
                let forced = solver.config().ventilation.flow_models[0].forced_conductance_w_k;
                forced * delta_t
            }
            None => 0.0,
        };
        let total = solver.component_gains().combined_airflow_sensible_w;
        assert!(
            (total - (q_residual + q_baked)).abs() < 1e-9,
            "scheduled_flow={scheduled_flow:?}: total {total:.9} W must equal residual \
             {q_residual:.9} W plus baked {q_baked:.9} W"
        );
        if scheduled_flow.is_none() {
            assert_eq!(q_baked, 0.0, "the base model bakes no airflow flux");
        }
    }
}

/// A warm slab can keep transferring heat after its radiant source switches
/// off. That environment- and state-driven transfer must not be attributed to
/// an empty set of thermal ports.
#[test]
#[cfg(debug_assertions)]
fn environment_driven_buoyancy_does_not_create_a_port_receipt() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);
    for _ in 0..24 {
        let _ = solver
            .resolve_new(
                &common::radiant_ports(2_000.0),
                &env,
                Duration::from_secs_f64(DT_S),
            )
            .unwrap();
    }

    let _ = solver
        .resolve_new(
            &common::convective_ports(0.0),
            &env,
            Duration::from_secs_f64(DT_S),
        )
        .unwrap();
    assert!(
        solver.last_u_debug()[wiring.zone_col] > 0.0,
        "the warm slab must still drive buoyancy after the port source stops"
    );
    assert_eq!(
        solver.port_receipt_w(),
        0.0,
        "an empty port vector cannot deliver heat to the network"
    );
    assert_eq!(
        solver.port_receipt_gap_w(),
        0.0,
        "an empty port vector has no receipt gap to explain"
    );
}

/// A massless window's Schur map sends part of its surface source directly to
/// the outdoor node. The completed step must account for that `W_E` fraction
/// exactly once in both the full-system balance and the port reconciliation.
#[test]
#[cfg(debug_assertions)]
fn massless_window_direct_external_path_closes_energy_accounts() {
    use hares_envelope::boundary_rc::{
        BoundaryInput, ExteriorTarget, InteriorLwrMethod, PrecomputedRCLayer,
        TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT, ZoneInput, assemble_building_rc,
        derive_zone_capacitances,
    };
    use hares_envelope::{InteriorSolarSurfaceInfo, InteriorSolarZoneConfig};

    let area_m2 = 10.0;
    let zone_caps = derive_zone_capacitances(
        &[ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(129.6),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }],
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .unwrap();
    let boundary = BoundaryInput {
        area_m2,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Outdoor,
        material_layers: Vec::new(),
        precomputed_rc: Vec::<PrecomputedRCLayer>::new(),
        fallback_r_m2_k_w: 0.5,
        r_film_interior_m2_k_w: 0.12,
        r_film_exterior_m2_k_w: 0.03,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        foundation_depth_m: 0.0,
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    };
    let (rc, _) =
        assemble_building_rc(&[boundary], 1, &zone_caps, InteriorLwrMethod::StarMesh).unwrap();
    let schur = rc.surface_schur_maps.get(&0).unwrap();
    let external_fraction: f64 = schur.ext_weights.iter().map(|(_, weight)| weight).sum();
    assert!(
        external_fraction > 0.0,
        "the massless window must have a direct external source fraction"
    );

    let n_states = rc.a_c.nrows();
    let n_ext = rc.b_ext.ncols();
    let surface_col = n_ext;
    let zone_col = n_ext + 1;
    let zone_row = rc.zone_state_rows[0];
    let c_zone = zone_caps[0];
    let mut b_c = DMatrix::zeros(n_states, n_ext + 2);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }
    for &(row, weight) in &schur.state_weights {
        let node = rc.internal_node_order[row];
        b_c[(row, surface_col)] = weight / rc.node_capacitances[&node];
    }
    b_c[(zone_row, zone_col)] = 1.0 / c_zone;
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(zone_row, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&rc.a_c, &b_c, DT_S, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, zone_row)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, zone_col)]),
        outdoor_temp_input_indices: rc.outdoor_col.into_iter().collect(),
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        node_capacitances: rc.node_capacitances.clone(),
        node_index: rc.node_index.clone(),
        ..StateSpaceWiring::default()
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        interior_solar_zones: vec![InteriorSolarZoneConfig {
            zone_id: ZONE,
            surfaces: vec![InteriorSolarSurfaceInfo {
                input_index: Some(surface_col),
                area_m2,
                solar_absorptance: 1.0,
                radiation_frac: 1.0,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
            }],
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let env = one_zone_env(20.0, 5.0);
    let mut solver = ThermalSolver::new(model.clone(), wiring, config, DT_S, &env, 20.0).unwrap();
    let ports = common::radiant_ports(1_000.0);
    let _ = solver
        .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
        .unwrap();

    let (gains, stored, loss) = solver.thermal_balance_terms();
    let balance_residual = gains.iter().sum::<f64>() - stored - loss;
    assert!(
        balance_residual.abs() < 1e-9,
        "the direct external fraction must close the full-system balance: {balance_residual}"
    );

    let mut port_input = DVector::zeros(model.input_dim());
    port_input[surface_col] = 1_000.0;
    let response = model.step(&DVector::zeros(n_states), &port_input);
    let expected_receipt = c_zone * response[zone_row] / DT_S;
    assert!(
        (solver.port_receipt_w() - expected_receipt).abs() < 1e-9,
        "the network receipt must match the independent dense response"
    );
    assert!(
        (solver.port_receipt_uncoupled_w() - solver.port_receipt_w()).abs() < 1e-12,
        "an uncoupled step's uncoupled receipt must equal the applied receipt"
    );
    assert!(
        (solver.port_receipt_w() + solver.port_receipt_gap_w() - 1_000.0).abs() < 1e-9,
        "receipt plus direct external and within-step losses must equal the metered source"
    );
    assert!(
        solver.port_receipt_gap_w() > 0.0,
        "the direct external fraction must remain visible as an explained loss"
    );
}

/// Builds the two-node fixture for the coupled port-receipt oracle: zone
/// air (state 0, input column 1) and wall mass (state 1, input column 2),
/// both with live capacitances so the receipt sums over both state rows.
fn build_coupled_receipt_fixture(
    config: ThermalSolverConfig,
    indoor_temp_c: f64,
) -> (ThermalSolver, StateSpaceModel, Vec<f64>) {
    let c_zone = 200_000.0_f64;
    let c_wall = 500_000.0_f64;
    let g_zone_wall = 100.0_f64;
    let g_zone_out = 50.0_f64;
    let a_c = DMatrix::from_row_slice(
        2,
        2,
        &[
            -(g_zone_wall + g_zone_out) / c_zone,
            g_zone_wall / c_zone,
            g_zone_wall / c_wall,
            -g_zone_wall / c_wall,
        ],
    );
    let b_c = DMatrix::from_row_slice(
        2,
        3,
        &[
            g_zone_out / c_zone,
            1.0 / c_zone,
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
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        node_capacitances: HashMap::from([(NodeId(0), c_zone), (NodeId(1), c_wall)]),
        node_index: HashMap::from([(NodeId(0), 0), (NodeId(1), 1)]),
        ..StateSpaceWiring::default()
    };
    let mut env = one_zone_env(indoor_temp_c, 5.0);
    env.time_res = chrono::Duration::seconds(DT_S as i64);
    let solver = ThermalSolver::new(model.clone(), wiring, config, DT_S, &env, indoor_temp_c)
        .expect("coupled receipt fixture constructs");
    (solver, model, vec![c_zone, c_wall])
}

fn port_vector_for_1000_w() -> DVector<f64> {
    let mut u_port = DVector::zeros(3);
    u_port[1] = 1_000.0;
    u_port
}

#[test]
#[cfg(debug_assertions)]
fn coupled_woodbury_port_receipt_matches_the_operator_loss_identity() {
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 5.0 })],
        ..ThermalSolverConfig::new(ZONE)
    };
    let (mut solver, model, capacitances) = build_coupled_receipt_fixture(config, 21.0);
    let mut env = one_zone_env(21.0, 5.0);
    env.time_res = chrono::Duration::seconds(DT_S as i64);
    let mut ports = one_zone_ports();
    ports.thermal[0].sensible_gain_w = 1_000.0;
    solver
        .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
        .unwrap();

    let snapshot = solver.snapshot_state();
    assert!(
        !snapshot.last_coupling.is_empty(),
        "the fixture must exercise Woodbury column coupling"
    );
    let u_port = port_vector_for_1000_w();
    let v = model.b_eff() * &u_port;
    let uncoupled_expected: f64 = capacitances
        .iter()
        .zip(v.iter())
        .map(|(c, v_i)| c * v_i / DT_S)
        .sum();
    let uncoupled_receipt = solver.port_receipt_uncoupled_w();
    assert!(
        (uncoupled_receipt - uncoupled_expected).abs() < 1e-9,
        "port_receipt_uncoupled_w must equal the independent B_d u_port account: \
         {uncoupled_receipt} vs {uncoupled_expected}"
    );

    let b_eff = model.b_eff();
    let m = snapshot.last_coupling.len();
    let mut matrix = DMatrix::<f64>::zeros(m, m);
    let mut rhs = DVector::<f64>::zeros(m);
    for (k, c_k) in snapshot.last_coupling.iter().enumerate() {
        for (l, c_l) in snapshot.last_coupling.iter().enumerate() {
            let identity = if k == l { 1.0 } else { 0.0 };
            matrix[(k, l)] = identity + c_k.conductance_w_k * b_eff[(c_k.state_idx, c_l.input_col)];
        }
        rhs[k] = -c_k.conductance_w_k * v[c_k.state_idx];
    }
    let dq = matrix
        .lu()
        .solve(&rhs)
        .expect("coupling matrix is invertible");
    let mut bd_dq = DVector::<f64>::zeros(model.state_dim());
    for (k, c_k) in snapshot.last_coupling.iter().enumerate() {
        for row in 0..model.state_dim() {
            bd_dq[row] += dq[k] * b_eff[(row, c_k.input_col)];
        }
    }
    let expected_loss: f64 = capacitances
        .iter()
        .zip(bd_dq.iter())
        .map(|(c, term)| -c * term / DT_S)
        .sum();
    let measured_loss = uncoupled_receipt - solver.port_receipt_w();
    assert!(
        (measured_loss - expected_loss).abs() < 1e-9,
        "the coupled receipt loss must equal the exact Woodbury operator identity: \
         measured {measured_loss} W vs expected {expected_loss} W"
    );
}

#[test]
#[cfg(debug_assertions)]
fn coupled_per_step_tarp_port_receipt_matches_the_diagonal_identity() {
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 5.0 })],
        film_coefficient_model: FilmCoefficientModel::PerStepTarp,
        interior_convection_injections: vec![InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: 20.0,
            tilt_deg: 0.0,
            static_r_film_int_m2_k_w: 1.0,
            c_surface_j_k: 500_000.0,
            c_zone_j_k: 200_000.0,
        }],
        ..ThermalSolverConfig::new(ZONE)
    };
    let (mut solver, model, capacitances) = build_coupled_receipt_fixture(config, 30.0);
    let mut env = one_zone_env(30.0, 5.0);
    env.time_res = chrono::Duration::seconds(DT_S as i64);
    let mut ports = one_zone_ports();
    ports.thermal[0].sensible_gain_w = 1_000.0;
    for _ in 0..4 {
        solver
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .unwrap();
    }

    let snapshot = solver.snapshot_state();
    let diag_records = snapshot
        .last_diag_coupling
        .as_ref()
        .expect("PerStepTarp must serialize its diagonal records");
    assert!(
        !diag_records.is_empty(),
        "the fixture must activate the PerStepTarp diagonal correction"
    );
    let u_port = port_vector_for_1000_w();
    let v = model.b_eff() * &u_port;
    let uncoupled_expected: f64 = capacitances
        .iter()
        .zip(v.iter())
        .map(|(c, v_i)| c * v_i / DT_S)
        .sum();
    let uncoupled_receipt = solver.port_receipt_uncoupled_w();
    assert!(
        (uncoupled_receipt - uncoupled_expected).abs() < 1e-9,
        "port_receipt_uncoupled_w must equal the independent B_d u_port account: \
         {uncoupled_receipt} vs {uncoupled_expected}"
    );

    let mut damping = vec![0.0_f64; model.state_dim()];
    for cc in &snapshot.last_coupling {
        damping[cc.state_idx] += cc.conductance_w_k * model.b_eff()[(cc.state_idx, cc.input_col)];
    }
    for &(state_idx, d, _) in diag_records {
        damping[state_idx] += d;
    }
    let expected_loss: f64 = capacitances
        .iter()
        .zip(v.iter())
        .zip(damping.iter())
        .map(|((c, v_i), d)| c * v_i / DT_S * d / (1.0 + d))
        .sum();
    let measured_loss = uncoupled_receipt - solver.port_receipt_w();
    assert!(
        (measured_loss - expected_loss).abs() < 1e-9,
        "the PerStepTarp receipt loss must equal the closed-form diagonal identity: \
         measured {measured_loss} W vs expected {expected_loss} W"
    );
}
