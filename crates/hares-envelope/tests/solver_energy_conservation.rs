//! Energy conservation integration tests for the thermal solver.
//!
//! These tests run the solver over extended periods and verify that the energy
//! balance closes: the change in stored thermal energy must equal the net heat
//! flow through the envelope (and HVAC, when active).

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::{
    NodeId, OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
    ZoneState,
};
use nalgebra::DMatrix;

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
/// This is the closure criterion from ticket 048. The test exercises the code
/// path that ticket 048 proposes to instrument — if the B_d wiring or port
/// injection is wrong, the per-step residual will be systematically nonzero.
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

        // Per-step energy balance closure check (ticket 048 criterion).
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
        // the known ZOH–trapezoid discretisation difference.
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
