//! Integration tests for state-space and RC network abstractions.
//!
//! These tests exercise the public API surface end-to-end -- building RC networks,
//! assembling continuous matrices, discretizing, and stepping -- rather than
//! duplicating the unit-level arithmetic checks already in the source modules.

use std::collections::HashMap;

use hares_envelope::{
    BoundaryInput, BuildingRC, ColumnCoupling, ExteriorTarget, InteriorLwrMethod, LayerInput,
    NodeId, OutputMapping, RCNetwork, ScalarSolveTarget, SolveScratch, StateSpaceModel,
    WoodburyScratch, ZoneInput, assemble_building_rc, coalesce_column_couplings,
    derive_zone_capacitances, discretize_auto, discretize_zoh, eigenvalue_check, matrix_exp,
    parallel_resistance,
};
use nalgebra::{DMatrix, DVector};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn node(id: u32) -> NodeId {
    NodeId(id)
}

fn assert_close(actual: f64, expected: f64, tol: f64, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual}, expected={expected}, delta={}",
        (actual - expected).abs()
    );
}

fn assert_matrix_close(actual: &DMatrix<f64>, expected: &DMatrix<f64>, tol: f64) {
    assert_eq!(
        actual.shape(),
        expected.shape(),
        "matrix shape mismatch: actual {:?} vs expected {:?}",
        actual.shape(),
        expected.shape()
    );
    for r in 0..actual.nrows() {
        for c in 0..actual.ncols() {
            let delta = (actual[(r, c)] - expected[(r, c)]).abs();
            assert!(
                delta <= tol,
                "matrix entry ({r},{c}): actual={}, expected={}, delta={delta}",
                actual[(r, c)],
                expected[(r, c)]
            );
        }
    }
}

/// Builds a simple 1R-1C RC network and returns the discrete state-space model
/// with the single interior node mapped to output 0.
fn build_1r1c_model(r: f64, c: f64, dt: f64) -> StateSpaceModel {
    let caps = HashMap::from([(node(1), c)]);
    let res = HashMap::from([((node(1), node(2)), r)]);
    let net = RCNetwork::from_elements(caps, res, vec![node(2)]).expect("valid 1R-1C network");
    let (a_c, b_c, _) = net.build_matrices().expect("1R-1C matrices");

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("1R-1C state-space model should be stable")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A node initially at T₀ with no heat input and ambient at 0 °C must decay
/// exponentially toward 0 °C.  After N steps of dt, the analytic solution is:
///   T(t) = T₀ × exp(−t / τ),  τ = R × C.
#[test]
fn single_node_rc_passive_decay() {
    let r = 2.0;
    let c = 500.0;
    let dt = 30.0;
    let t0 = 25.0;
    let n_steps = 200usize;

    let model = build_1r1c_model(r, c, dt);

    let mut x = DVector::from_row_slice(&[t0]);
    let u = DVector::from_row_slice(&[0.0]); // ambient = 0 °C

    for _ in 0..n_steps {
        x = model.step(&x, &u);
    }

    let t_elapsed = dt * n_steps as f64;
    let tau = r * c;
    let expected = t0 * (-t_elapsed / tau).exp();

    // Crank-Nicolson is O(dt²) per step, so accumulated error over 200 steps
    // is small but not at machine epsilon. For dt=30, tau=1000: error ~ O(dt²/tau²) per step.
    assert_close(x[0], expected, 1e-4, "temperature after decay");
    assert!(
        x[0] > 0.0,
        "temperature must still be positive (decaying not reversed)"
    );
    assert!(x[0] < t0, "temperature must be lower than initial");
}

/// With a constant heat injection Q [W] and fixed ambient, the steady-state
/// temperature satisfies Ohm's thermal law: T_ss = T_ambient + Q × R.
#[test]
fn steady_state_matches_ohms_law() {
    let r = 3.0; // K/W
    let c = 1_000.0; // J/K
    let q = 50.0; // W
    let t_ambient = 20.0; // °C
    let dt = 60.0;

    // State: one interior node (node 1).
    // Input 0 = ambient temperature; input 1 = injected heat power [W] normalised by C.
    // We need a model where u = [T_ambient, Q_normalized].
    // Build 1R-1C and add a direct heat injection port at the node.
    let caps = HashMap::from([(node(1), c)]);
    let res = HashMap::from([((node(1), node(2)), r)]);
    let net = RCNetwork::from_elements(caps, res, vec![node(2)]).expect("valid 1R-1C network");
    let (a_c, b_c_base, _) = net.build_matrices().expect("1R-1C matrices");

    // Extend B_c with a second input column for direct heat injection: dT/dt += Q/C.
    // b_c_base is 1×1 (one state, one external node).  Append a column for heat injection.
    let mut b_c = DMatrix::zeros(1, 2);
    b_c[(0, 0)] = b_c_base[(0, 0)]; // ambient coupling
    b_c[(0, 1)] = 1.0 / c; // direct injection: 1 W → 1/C K/s

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };

    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("state-space model must build");

    // Drive to steady state: 10 × τ = 10 × R × C steps at dt = 60 s.
    let tau_steps = ((10.0 * r * c) / dt).ceil() as usize;
    let u = DVector::from_row_slice(&[t_ambient, q]);
    let mut x = DVector::from_row_slice(&[t_ambient]); // start at ambient

    for _ in 0..tau_steps {
        x = model.step(&x, &u);
    }

    let expected_ss = t_ambient + q * r;
    // After 10τ the error is exp(-10) ≈ 4.5e-5 of the total range; well within 0.05 K.
    assert_close(x[0], expected_ss, 0.05, "steady-state temperature");
}

/// The RC time constant τ = R × C is defined as the time at which the step
/// response reaches (1 − 1/e) ≈ 63.2 % of its final value.  Verify this
/// from a cold start driven to steady-state, measuring the fraction reached
/// after exactly τ seconds.
#[test]
fn time_constant_matches_rc() {
    let r = 4.0;
    let c = 250.0;
    let tau = r * c;
    let dt = 1.0; // small dt for step accuracy near τ
    let t_ambient = 30.0;

    let model = build_1r1c_model(r, c, dt);

    let u = DVector::from_row_slice(&[t_ambient]);
    let mut x = DVector::from_row_slice(&[0.0]); // start at 0 °C

    let tau_steps = tau.round() as usize; // dt = 1 s, so steps ≈ τ
    for _ in 0..tau_steps {
        x = model.step(&x, &u);
    }

    // Expected fraction of final value at t = τ.
    let fraction_reached = x[0] / t_ambient;
    let target = 1.0 - (-1.0_f64).exp(); // ≈ 0.6321

    // ZOH is exact for piecewise-constant inputs; 0.5 % tolerance.
    assert!(
        (fraction_reached - target).abs() < 0.005,
        "fraction at τ={tau}: actual={fraction_reached:.6}, expected≈{target:.6}"
    );
}

/// A properly constructed RC model must produce all discrete eigenvalues with
/// |λ| < 1 (strictly stable), confirmed by `eigenvalue_check`.
#[test]
fn eigenvalue_check_stable_model() {
    let r = 2.0;
    let c = 1_000.0;
    let dt = 60.0;

    let caps = HashMap::from([(node(1), c)]);
    let res = HashMap::from([((node(1), node(2)), r)]);
    let net = RCNetwork::from_elements(caps, res, vec![node(2)]).expect("valid 1R-1C network");
    let (a_c, b_c, _) = net.build_matrices().expect("matrices");

    let (a_d, _) = discretize_zoh(&a_c, &b_c, dt).expect("ZOH discretization");
    let result = eigenvalue_check(&a_c, &a_d).expect("stable 1R-1C must pass eigenvalue_check");

    assert!(
        result.continuous_stable,
        "continuous eigenvalue must be negative real"
    );
    assert!(
        result.discrete_stable,
        "discrete eigenvalue must have |λ| < 1"
    );
}

/// For a 2-node RC network (two internal nodes sharing a resistor, each
/// connected to a separate boundary), eigenvalue_check must still pass
/// and both discrete eigenvalues must be in (0, 1).
#[test]
fn two_node_rc_both_eigenvalues_stable() {
    // Node 1 (C=500) ← R12=1 → Node 2 (C=200)
    // Node 1 ← R1ext=2 → ext node 10
    // Node 2 ← R2ext=3 → ext node 11
    let caps = HashMap::from([(node(1), 500.0), (node(2), 200.0)]);
    let res = HashMap::from([
        ((node(1), node(2)), 1.0),
        ((node(1), node(10)), 2.0),
        ((node(2), node(11)), 3.0),
    ]);
    let net =
        RCNetwork::from_elements(caps, res, vec![node(10), node(11)]).expect("valid 2-node RC");
    let (a_c, b_c, _) = net.build_matrices().expect("matrices");

    let dt = 30.0;
    let (a_d, _) = discretize_zoh(&a_c, &b_c, dt).expect("ZOH discretization");
    let result = eigenvalue_check(&a_c, &a_d).expect("2-node stable RC must pass eigenvalue_check");

    assert!(
        result.continuous_stable,
        "all continuous eigenvalues must be negative real"
    );
    assert!(
        result.discrete_stable,
        "all discrete eigenvalues must have |λ| < 1"
    );

    let eigs = a_d.complex_eigenvalues();
    for (i, lambda) in eigs.iter().enumerate() {
        assert!(
            lambda.norm() < 1.0,
            "discrete eigenvalue {i}: |λ|={} must be < 1",
            lambda.norm()
        );
        assert!(
            lambda.norm() > 0.0,
            "discrete eigenvalue {i}: |λ|={} must be > 0 (RC decay, not dead-beat)",
            lambda.norm()
        );
    }
}

/// `parallel_resistance(R1, R2)` must equal R1×R2/(R1+R2) exactly for
/// representative values, including the limit cases of equal and very
/// asymmetric resistors.
#[test]
fn parallel_resistance_calculation() {
    // Exact rational: 3 ∥ 6 = 18/9 = 2
    assert_close(
        parallel_resistance(3.0, 6.0),
        2.0,
        f64::EPSILON * 4.0,
        "3 ∥ 6",
    );

    // 1 ∥ 1 = 0.5
    assert_close(
        parallel_resistance(1.0, 1.0),
        0.5,
        f64::EPSILON * 2.0,
        "1 ∥ 1",
    );

    // Very different values: 1 ∥ 1000 ≈ 0.999
    let expected_asymmetric = 1.0 * 1_000.0 / (1.0 + 1_000.0);
    assert_close(
        parallel_resistance(1.0, 1_000.0),
        expected_asymmetric,
        f64::EPSILON * 4.0,
        "1 ∥ 1000",
    );

    // Commutativity: R1 ∥ R2 = R2 ∥ R1 to within floating-point rounding.
    assert_close(
        parallel_resistance(3.0, 7.0),
        parallel_resistance(7.0, 3.0),
        f64::EPSILON * 4.0,
        "parallel_resistance commutativity",
    );
}

/// `matrix_exp(0)` must return the identity matrix.  The Padé implementation
/// short-circuits on zero norm, so this also validates that branch.
#[test]
fn matrix_exponential_identity() {
    let zero_2x2 = DMatrix::<f64>::zeros(2, 2);
    let result = matrix_exp(&zero_2x2).unwrap();
    let expected = DMatrix::<f64>::identity(2, 2);
    assert_matrix_close(&result, &expected, f64::EPSILON * 4.0);

    // Larger zero matrix
    let zero_4x4 = DMatrix::<f64>::zeros(4, 4);
    let result4 = matrix_exp(&zero_4x4).unwrap();
    let expected4 = DMatrix::<f64>::identity(4, 4);
    assert_matrix_close(&result4, &expected4, f64::EPSILON * 4.0);
}

/// A continuous-time stable RC model must produce a discrete model that is
/// also stable regardless of the timestep, as long as dt is positive.
/// Tests several dt values to confirm stability is preserved under ZOH.
#[test]
fn discretization_preserves_stability() {
    let caps = HashMap::from([(node(1), 800.0), (node(2), 400.0)]);
    let res = HashMap::from([
        ((node(1), node(2)), 1.5),
        ((node(1), node(10)), 3.0),
        ((node(2), node(11)), 2.0),
    ]);
    let net =
        RCNetwork::from_elements(caps, res, vec![node(10), node(11)]).expect("valid 2-node RC");
    let (a_c, b_c, _) = net.build_matrices().expect("matrices");

    // Confirm continuous stability (negative real eigenvalues).
    let cont_eigs = a_c.clone().complex_eigenvalues();
    for (i, lambda) in cont_eigs.iter().enumerate() {
        assert!(
            lambda.re < 0.0,
            "continuous eigenvalue {i} must have negative real part, got re={}",
            lambda.re
        );
    }

    // ZOH discretization must yield |λ_d| < 1 for a range of timesteps.
    for &dt in &[1.0_f64, 30.0, 60.0, 300.0, 900.0] {
        let (a_d, _) = discretize_zoh(&a_c, &b_c, dt)
            .unwrap_or_else(|e| panic!("discretize_zoh failed for dt={dt}: {e}"));

        let disc_eigs = a_d.complex_eigenvalues();
        for (i, lambda) in disc_eigs.iter().enumerate() {
            assert!(
                lambda.norm() < 1.0,
                "dt={dt}: discrete eigenvalue {i} |λ|={} must be < 1",
                lambda.norm()
            );
        }
    }
}

/// Building a `StateSpaceModel` via the full RC → continuous → discrete
/// pipeline and then stepping it must match the analytic step-response formula
/// for a simple 1R-1C circuit after an arbitrary number of steps.
/// This validates the end-to-end integration across all three public modules.
#[test]
fn rc_network_to_state_space_pipeline_matches_analytic() {
    let r = 1.0;
    let c = 1_000.0;
    let dt = 60.0;
    let t0 = 20.0;
    let t_ambient = 5.0;
    let n_steps = 50usize;

    let model = build_1r1c_model(r, c, dt);
    let mut x = DVector::from_row_slice(&[t0]);
    let u = DVector::from_row_slice(&[t_ambient]);

    for _ in 0..n_steps {
        x = model.step(&x, &u);
    }

    let t_elapsed = dt * n_steps as f64;
    let tau = r * c;
    // Analytic: T(t) = T_amb + (T₀ − T_amb) × exp(−t/τ)
    let expected = t_ambient + (t0 - t_ambient) * (-t_elapsed / tau).exp();

    assert_close(x[0], expected, 0.01, "end-to-end pipeline temperature");
}

// ---------------------------------------------------------------------------
// discretize_auto parity on radiation-coupled building topologies
// ---------------------------------------------------------------------------

fn make_boundary(
    area_m2: f64,
    interior_zone_idx: usize,
    exterior: ExteriorTarget,
    material_layers: Vec<LayerInput>,
) -> BoundaryInput {
    BoundaryInput {
        area_m2,
        interior_zone_idx,
        exterior,
        material_layers,
        precomputed_rc: Vec::new(),
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 2.5,
        r_film_interior_m2_k_w: 0.12,
        r_film_exterior_m2_k_w: hares_envelope::boundary_rc::R_FILM_EXTERIOR_M2_K_W,
        framing_factor: None,
        interior_emissivity: hares_envelope::EMISSIVITY_DEFAULT,
        exterior_emissivity: hares_envelope::EMISSIVITY_DEFAULT,
        ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    }
}

/// A one-zone envelope with a layered wall and roof, assembled through the
/// given interior-LWR method. The conductance spread between the thin
/// high-conductivity skins and the thick insulation is what makes these
/// radiation-coupled topologies sensitive to LU discretization.
fn build_layered_building_rc(method: InteriorLwrMethod) -> BuildingRC {
    let zones = vec![ZoneInput {
        floor_area_m2: Some(120.0),
        volume_m3: Some(300.0),
        temperature_capacitance_multiplier: 7.0,
    }];
    let caps = derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
        .expect("zone capacitances");

    let wall = vec![
        LayerInput {
            thickness_m: 0.012,
            conductivity_w_m_k: 0.9,
            density_kg_m3: 1400.0,
            specific_heat_j_kg_k: 840.0,
            area_m2: 40.0,
        },
        LayerInput {
            thickness_m: 0.09,
            conductivity_w_m_k: 0.04,
            density_kg_m3: 30.0,
            specific_heat_j_kg_k: 840.0,
            area_m2: 40.0,
        },
        LayerInput {
            thickness_m: 0.012,
            conductivity_w_m_k: 0.16,
            density_kg_m3: 700.0,
            specific_heat_j_kg_k: 1200.0,
            area_m2: 40.0,
        },
    ];
    let roof = vec![
        LayerInput {
            thickness_m: 0.01,
            conductivity_w_m_k: 0.2,
            density_kg_m3: 900.0,
            specific_heat_j_kg_k: 900.0,
            area_m2: 80.0,
        },
        LayerInput {
            thickness_m: 0.2,
            conductivity_w_m_k: 0.04,
            density_kg_m3: 30.0,
            specific_heat_j_kg_k: 840.0,
            area_m2: 80.0,
        },
    ];

    let boundaries = vec![
        make_boundary(40.0, 0, ExteriorTarget::Outdoor, wall),
        make_boundary(80.0, 0, ExteriorTarget::Outdoor, roof),
    ];
    let (rc, _) =
        assemble_building_rc(&boundaries, 1, &caps, method).expect("building RC assembly");
    rc
}

/// The original direct-ZOH operation sequence, kept independent of the
/// production helper shared by `discretize_auto` and `discretize_zoh`.
fn direct_zoh_lu_reference(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
) -> (DMatrix<f64>, DMatrix<f64>) {
    let a_d = matrix_exp(&(a_c * dt)).expect("reference matrix exponential");
    let identity = DMatrix::<f64>::identity(a_c.nrows(), a_c.ncols());
    let rhs = (&a_d - identity) * b_c;
    let b_d = a_c.clone().lu().solve(&rhs).expect("reference LU solve");
    (a_d, b_d)
}

fn assert_matrix_bits_equal(actual: &DMatrix<f64>, expected: &DMatrix<f64>, label: &str) {
    assert_eq!(actual.shape(), expected.shape(), "{label}: shape mismatch");
    for row in 0..actual.nrows() {
        for col in 0..actual.ncols() {
            assert_eq!(
                actual[(row, col)].to_bits(),
                expected[(row, col)].to_bits(),
                "{label}: ({row},{col}) differs: actual={} ({:#018x}) expected={} ({:#018x})",
                actual[(row, col)],
                actual[(row, col)].to_bits(),
                expected[(row, col)],
                expected[(row, col)].to_bits()
            );
        }
    }
}

/// Both public discretization entry points must reproduce the original direct
/// LU sequence bit for bit on Star-Mesh and ScriptF (LWR) building topologies.
/// The independent reference prevents a shared-helper regression from passing
/// merely because both entry points drift together.
#[test]
fn discretization_matches_direct_lu_reference_on_star_mesh_and_lwr_networks() {
    for method in [InteriorLwrMethod::StarMesh, InteriorLwrMethod::ScriptF] {
        let rc = build_layered_building_rc(method);
        for dt in [1.0_f64, 60.0, 900.0] {
            let (a_expected, b_expected) = direct_zoh_lu_reference(&rc.a_c, &rc.b_ext, dt);
            let (a_auto, b_auto) =
                discretize_auto(&rc.a_c, &rc.b_ext, dt).expect("discretize_auto");
            let (a_zoh, b_zoh) = discretize_zoh(&rc.a_c, &rc.b_ext, dt).expect("discretize_zoh");
            for (label, a_actual, b_actual) in [("auto", &a_auto, &b_auto), ("zoh", &a_zoh, &b_zoh)]
            {
                assert_matrix_bits_equal(
                    a_actual,
                    &a_expected,
                    &format!("{method:?} {label} dt={dt} A_d"),
                );
                assert_matrix_bits_equal(
                    b_actual,
                    &b_expected,
                    &format!("{method:?} {label} dt={dt} B_d"),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Full-column Woodbury coupling oracles
// ---------------------------------------------------------------------------

fn exact_zoh_matrices(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
) -> (DMatrix<f64>, DMatrix<f64>) {
    let a_d = matrix_exp(&(a_c * dt)).expect("exact matrix exponential");
    let identity = DMatrix::<f64>::identity(a_c.nrows(), a_c.ncols());
    let rhs = (&a_d - &identity) * b_c;
    let b_d = a_c.clone().lu().solve(&rhs).expect("exact ZOH solve");
    (a_d, b_d)
}

/// Two-node RC model with a direct zone-air injection column at input 0 and
/// direct mass injection at input 2. Input 1 drives the outdoor ambient via
/// the envelope conductances.
fn two_node_coupling_model(
    dt: f64,
    c_zone: f64,
    c_mass: f64,
    g_zone_mass: f64,
    g_zone_out: f64,
    g_mass_out: f64,
) -> (StateSpaceModel, DMatrix<f64>, DMatrix<f64>) {
    let a_c = DMatrix::from_row_slice(
        2,
        2,
        &[
            -(g_zone_mass + g_zone_out) / c_zone,
            g_zone_mass / c_zone,
            g_zone_mass / c_mass,
            -(g_zone_mass + g_mass_out) / c_mass,
        ],
    );
    let b_c = DMatrix::from_row_slice(
        2,
        3,
        &[
            1.0 / c_zone,
            g_zone_out / c_zone,
            0.0,
            0.0,
            g_mass_out / c_mass,
            1.0 / c_mass,
        ],
    );
    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
        input_to_output: vec![],
    };
    let model =
        StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).expect("two-node model builds");
    (model, a_c, b_c)
}

fn dense_column_coupling_step(
    model: &StateSpaceModel,
    x: &DVector<f64>,
    u: &DVector<f64>,
    couplings: &[ColumnCoupling],
) -> DVector<f64> {
    let x_raw = model.n_mat() * x + model.b_eff() * u;
    let m = couplings.len();
    if m == 0 {
        return x_raw;
    }
    let mut matrix = DMatrix::<f64>::identity(m, m);
    for k in 0..m {
        for l in 0..m {
            matrix[(k, l)] += couplings[k].conductance_w_k
                * model.b_eff()[(couplings[k].state_idx, couplings[l].input_col)];
        }
    }
    let mut rhs = DVector::zeros(m);
    for k in 0..m {
        rhs[k] = couplings[k].conductance_w_k
            * (couplings[k].driving_temp_c - x_raw[couplings[k].state_idx]);
    }
    let q = matrix.lu().solve(&rhs).expect("dense oracle solves");
    let mut x_next = x_raw;
    for k in 0..m {
        let col = couplings[k].input_col;
        for row in 0..model.state_dim() {
            x_next[row] += q[k] * model.b_eff()[(row, col)];
        }
    }
    x_next
}

#[test]
fn column_coupling_is_exact_dc_fixed_point_across_conductance_and_timestep() {
    let c_zone = 1.2e6;
    let c_mass = 1.5e7;
    let (_, a_c, b_c) = two_node_coupling_model(60.0, c_zone, c_mass, 300.0, 50.0, 30.0);
    let u = DVector::from_row_slice(&[2000.0, -5.0, 0.0]);
    let t_out = u[1];
    for h in [50.0_f64, 200.0, 1000.0, 5000.0] {
        let zone_only = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: h,
            driving_temp_c: t_out,
        }];
        let both = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: h,
                driving_temp_c: t_out,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 2,
                conductance_w_k: h,
                driving_temp_c: t_out,
            },
        ];
        for (couplings, coupled_mass) in [(&zone_only[..], false), (&both[..], true)] {
            let mut a_exact = a_c.clone();
            a_exact[(0, 0)] -= h / c_zone;
            let mut force = &b_c * &u;
            force[0] += h * t_out / c_zone;
            if coupled_mass {
                a_exact[(1, 1)] -= h / c_mass;
                force[1] += h * t_out / c_mass;
            }
            let x_dc = (-a_exact)
                .lu()
                .solve(&force)
                .expect("DC equilibrium solves");
            let scale = x_dc.iter().fold(1.0_f64, |acc, value| acc.max(value.abs()));
            for dt in [60.0_f64, 300.0, 900.0, 3600.0, 36000.0] {
                let (model, _, _) = two_node_coupling_model(dt, c_zone, c_mass, 300.0, 50.0, 30.0);
                let mut scratch = WoodburyScratch::new(model.state_dim(), couplings.len());
                let mut out = DVector::zeros(model.state_dim());
                model
                    .step_with_column_coupling_into(&x_dc, &u, couplings, &mut scratch, &mut out)
                    .expect("DC fixed point step succeeds");
                let max_error = (0..out.len())
                    .map(|row| (out[row] - x_dc[row]).abs())
                    .fold(0.0_f64, f64::max);
                assert!(
                    max_error / scale * 100.0 < 1e-9,
                    "H={h} dt={dt} coupled_mass={coupled_mass}: relative error {:.3e}%",
                    max_error / scale * 100.0
                );
            }
        }
    }
}

#[test]
fn two_node_thirty_day_benchmark_tracks_exact_zoh_dynamics() {
    let c_zone = 1.0e8;
    let c_mass = 4.0e8;
    let h = 50.0;
    let dt_cases = [3600.0_f64, 1800.0, 900.0, 300.0];
    for dt in dt_cases {
        let (model, a_c, b_c) = two_node_coupling_model(dt, c_zone, c_mass, 250.0, 40.0, 25.0);
        let mut a_exact = a_c.clone();
        a_exact[(0, 0)] -= h / c_zone;
        let mut b_exact = b_c.clone();
        b_exact[(0, 1)] += h / c_zone;
        let (a_d_exact, b_d_exact) = exact_zoh_matrices(&a_exact, &b_exact, dt);
        let mut x_exact = DVector::from_row_slice(&[22.0, 18.0]);
        let mut x_coupled = x_exact.clone();
        let mut scratch = WoodburyScratch::new(2, 1);
        let mut out = DVector::zeros(2);
        let steps = (30.0 * 86400.0 / dt).round() as usize;
        for step in 0..steps {
            let t = step as f64 * dt;
            let phase = 2.0 * std::f64::consts::PI * t / 86400.0;
            let outdoor = 10.0 + 12.0 * phase.sin();
            let heat = 500.0 + 300.0 * (phase + 1.0).sin();
            let u = DVector::from_row_slice(&[heat, outdoor, 0.0]);
            x_exact = &a_d_exact * &x_exact + &b_d_exact * &u;
            let coupling = [ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: h,
                driving_temp_c: outdoor,
            }];
            model
                .step_with_column_coupling_into(&x_coupled, &u, &coupling, &mut scratch, &mut out)
                .expect("benchmark step succeeds");
            x_coupled.copy_from(&out);
        }
        let scale = x_exact
            .iter()
            .fold(1.0_f64, |acc, value| acc.max(value.abs()));
        let max_error = (0..2)
            .map(|row| (x_coupled[row] - x_exact[row]).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_error / scale * 100.0 < 0.01,
            "dt={dt}: relative error {:.5}% exceeds 0.01%",
            max_error / scale * 100.0
        );
    }
}

fn stiff_three_node_model(dt: f64) -> (StateSpaceModel, DMatrix<f64>, DMatrix<f64>) {
    let c_zone = 1.2e5;
    let c_attic = 3.0e4;
    let c_mass = 8.0e6;
    let g_za = 150.0;
    let g_zm = 200.0;
    let g_am = 100.0;
    let g_zo = 20.0;
    let g_ao = 150.0;
    let g_mo = 20.0;
    let a_c = DMatrix::from_row_slice(
        3,
        3,
        &[
            -(g_za + g_zm + g_zo) / c_zone,
            g_za / c_zone,
            g_zm / c_zone,
            g_za / c_attic,
            -(g_za + g_am + g_ao) / c_attic,
            g_am / c_attic,
            g_zm / c_mass,
            g_am / c_mass,
            -(g_zm + g_am + g_mo) / c_mass,
        ],
    );
    let b_c = DMatrix::from_row_slice(
        3,
        3,
        &[
            1.0 / c_zone,
            0.0,
            g_zo / c_zone,
            0.0,
            1.0 / c_attic,
            g_ao / c_attic,
            0.0,
            0.0,
            g_mo / c_mass,
        ],
    );
    let mapping = OutputMapping {
        output_count: 3,
        node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0), (2, 2, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("stiff attic model builds");
    (model, a_c, b_c)
}

#[test]
fn stiff_three_node_vented_attic_multi_coupling_matches_exact_dynamics() {
    let dt = 3600.0_f64;
    let c_zone = 1.2e5;
    let c_attic = 3.0e4;
    let t_out = 10.0;
    for ratio in [10.0_f64, 100.0] {
        let h_zone = ratio * c_zone / dt;
        let h_attic = ratio * c_attic / dt;
        let (model, a_c, b_c) = stiff_three_node_model(dt);
        let couplings = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: h_zone,
                driving_temp_c: t_out,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: h_attic,
                driving_temp_c: t_out,
            },
        ];
        let mut a_exact = a_c.clone();
        a_exact[(0, 0)] -= h_zone / c_zone;
        a_exact[(1, 1)] -= h_attic / c_attic;
        let (a_d_exact, b_d_exact) = exact_zoh_matrices(&a_exact, &b_c, dt);
        let u_exact = DVector::from_row_slice(&[h_zone * t_out, h_attic * t_out, t_out]);
        let u = DVector::from_row_slice(&[0.0, 0.0, t_out]);
        let mut x_exact = DVector::from_row_slice(&[30.0, 45.0, 20.0]);
        let mut x_coupled = x_exact.clone();
        let mut scratch = WoodburyScratch::new(3, 2);
        let mut out = DVector::zeros(3);
        let mut running_max = 45.0_f64;
        for _ in 0..48 {
            x_exact = &a_d_exact * &x_exact + &b_d_exact * &u_exact;
            model
                .step_with_column_coupling_into(&x_coupled, &u, &couplings, &mut scratch, &mut out)
                .expect("stiff coupled step succeeds");
            x_coupled.copy_from(&out);
            for &value in x_coupled.iter() {
                assert!(value.is_finite(), "ratio={ratio}: non-finite state {value}");
                assert!(
                    value >= t_out - 1e-9 && value <= 45.0 + 1e-9,
                    "ratio={ratio}: state {value} overshoots the physical range"
                );
            }
            let step_max = x_coupled.iter().fold(f64::NEG_INFINITY, |a, &b| a.max(b));
            assert!(
                step_max <= running_max + 1e-9,
                "ratio={ratio}: temperature maximum increased from {running_max} to {step_max}"
            );
            running_max = running_max.max(step_max);
        }
        let scale = x_exact
            .iter()
            .fold(1.0_f64, |acc, value| acc.max(value.abs()));
        let max_error = (0..3)
            .map(|row| (x_coupled[row] - x_exact[row]).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_error / scale * 100.0 < 0.25,
            "ratio={ratio}: relative error {:.4}% exceeds 0.25%",
            max_error / scale * 100.0
        );

        let homogeneous = [
            ColumnCoupling {
                driving_temp_c: 0.0,
                ..couplings[0]
            },
            ColumnCoupling {
                driving_temp_c: 0.0,
                ..couplings[1]
            },
        ];
        let mut q_scratch = WoodburyScratch::new(3, 2);
        model
            .factor_column_couplings(&homogeneous, &mut q_scratch)
            .expect("homogeneous factor succeeds");
        let zero_u = DVector::zeros(3);
        let mut step_map = DMatrix::zeros(3, 3);
        let mut column = DVector::zeros(3);
        for basis in 0..3 {
            let mut x = DVector::zeros(3);
            x[basis] = 1.0;
            let n_x = model.n_mat() * &x;
            model
                .step_with_column_coupling_from_nx_into(&n_x, &zero_u, &mut column, &mut q_scratch)
                .expect("homogeneous step succeeds");
            for row in 0..3 {
                step_map[(row, basis)] = column[row];
            }
        }
        let eigenvalues = step_map.complex_eigenvalues();
        assert!(
            eigenvalues.iter().any(|lambda| lambda.re > 1e-6),
            "ratio={ratio}: expected a persistent real mode, got {eigenvalues:?}"
        );
        for lambda in eigenvalues.iter() {
            assert!(
                lambda.im.abs() <= 1e-9,
                "ratio={ratio}: complex eigenvalue {lambda:?}"
            );
            assert!(
                lambda.re >= -1e-12 && lambda.re < 1.0,
                "ratio={ratio}: eigenvalue {lambda:?} outside (0, 1) with numerical tolerance"
            );
        }
    }
}

fn coupling_oracle_model() -> StateSpaceModel {
    StateSpaceModel::from_discrete(
        DMatrix::from_row_slice(2, 2, &[0.80, 0.05, 0.02, 0.75]),
        DMatrix::from_row_slice(2, 2, &[0.10, 0.02, 0.03, 0.12]),
        DMatrix::identity(2, 2),
        DMatrix::zeros(2, 2),
    )
    .expect("coupling oracle model builds")
}

#[test]
fn duplicate_pair_block_and_signed_coalescing_match_dense_oracle() {
    let model = coupling_oracle_model();
    let x = DVector::from_row_slice(&[22.0, 19.0]);
    let u = DVector::from_row_slice(&[1.5, -0.5]);

    let psd_block = [
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 5.0,
            driving_temp_c: 10.0,
        },
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 6.0,
            driving_temp_c: 15.0,
        },
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 4.0,
            driving_temp_c: 20.0,
        },
    ];
    let mut coalesced = Vec::with_capacity(psd_block.len());
    coalesce_column_couplings(&psd_block, 2, 2, &mut coalesced)
        .expect("PSD block coalescing succeeds");
    assert_eq!(
        coalesced.len(),
        3,
        "distinct temperatures must stay separate"
    );
    let expected = dense_column_coupling_step(&model, &x, &u, &coalesced);
    let mut scratch = WoodburyScratch::new(2, 3);
    let mut out = DVector::zeros(2);
    model
        .step_with_column_coupling_into(&x, &u, &coalesced, &mut scratch, &mut out)
        .expect("PSD block step succeeds");
    for row in 0..2 {
        assert!(
            (out[row] - expected[row]).abs() <= 1e-9,
            "PSD block row {row}: actual={} expected={}",
            out[row],
            expected[row]
        );
    }

    let cancellation_guard = [
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 100.0,
            driving_temp_c: 20.0,
        },
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: -100.0,
            driving_temp_c: 10.0,
        },
        ColumnCoupling {
            state_idx: 1,
            input_col: 1,
            conductance_w_k: -0.5,
            driving_temp_c: 15.0,
        },
    ];
    let mut coalesced = Vec::with_capacity(cancellation_guard.len());
    coalesce_column_couplings(&cancellation_guard, 2, 2, &mut coalesced)
        .expect("cancellation guard coalescing succeeds");
    assert_eq!(coalesced.len(), 3);
    let net_product: f64 = coalesced
        .iter()
        .map(|coupling| coupling.conductance_w_k * coupling.driving_temp_c)
        .sum();
    assert!(
        net_product.abs() > 1.0,
        "distinct driving temperatures must not cancel their net h*T_drive"
    );
    let expected = dense_column_coupling_step(&model, &x, &u, &coalesced);
    let mut scratch = WoodburyScratch::new(2, 3);
    model
        .step_with_column_coupling_into(&x, &u, &coalesced, &mut scratch, &mut out)
        .expect("signed residual step succeeds");
    for row in 0..2 {
        assert!(
            (out[row] - expected[row]).abs() <= 1e-9,
            "signed residual row {row}: actual={} expected={}",
            out[row],
            expected[row]
        );
    }
}

#[test]
fn coalescing_preserves_the_raw_coupling_operator() {
    let model = coupling_oracle_model();
    let coupling = |state_idx, input_col, conductance_w_k, driving_temp_c| ColumnCoupling {
        state_idx,
        input_col,
        conductance_w_k,
        driving_temp_c,
    };
    let raw = [
        coupling(0, 0, 2.0, 20.0),
        coupling(0, 0, 3.0, 20.0),
        coupling(0, 0, 4.0, 15.0),
        coupling(0, 0, -4.0, 25.0),
        coupling(1, 1, 7.0, 10.0),
        coupling(1, 1, -7.0, 10.0),
        coupling(0, 0, 1.0, -0.0),
        coupling(0, 0, 1.0, 0.0),
    ];
    let mut coalesced = Vec::with_capacity(raw.len());
    coalesce_column_couplings(&raw, 2, 2, &mut coalesced).expect("coalescing succeeds");
    assert_eq!(coalesced.len(), 5);

    let x = DVector::from_row_slice(&[22.0, 19.0]);
    let u = DVector::from_row_slice(&[1.5, -0.5]);
    let expected = dense_column_coupling_step(&model, &x, &u, &raw);
    let mut scratch = WoodburyScratch::new(2, coalesced.len());
    let mut out = DVector::zeros(2);
    model
        .step_with_column_coupling_into(&x, &u, &coalesced, &mut scratch, &mut out)
        .expect("coalesced step succeeds");
    for row in 0..2 {
        assert_close(out[row], expected[row], 1e-10, "coalesced operator");
    }
}

#[test]
fn general_lu_matches_dense_oracle_when_multiple_rows_require_pivoting() {
    // With unit conductances and diagonal coupling sites, M = I + B. The
    // nonnegative off-diagonal entries force a row swap at both LU pivots.
    let model = StateSpaceModel::from_discrete(
        DMatrix::identity(3, 3) * 0.5,
        DMatrix::from_row_slice(3, 3, &[0.0, 5.0, 0.0, 4.0, 0.0, 5.0, 3.0, 0.0, 0.0]),
        DMatrix::identity(3, 3),
        DMatrix::zeros(3, 3),
    )
    .expect("pivoting model builds");
    let couplings = [
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        },
        ColumnCoupling {
            state_idx: 1,
            input_col: 1,
            conductance_w_k: 1.0,
            driving_temp_c: 20.0,
        },
        ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 1.0,
            driving_temp_c: 30.0,
        },
    ];
    let x = DVector::zeros(3);
    let u = DVector::zeros(3);
    let expected = dense_column_coupling_step(&model, &x, &u, &couplings);
    let mut scratch = WoodburyScratch::new(3, 3);
    let mut out = DVector::zeros(3);
    model
        .step_with_column_coupling_into(&x, &u, &couplings, &mut scratch, &mut out)
        .expect("pivoted step succeeds");
    for row in 0..3 {
        assert_close(out[row], expected[row], 1e-12, "pivoted step");
    }

    let v = DVector::from_row_slice(&[0.5, -1.5, 2.0]);
    let expected = dense_column_response_integration(&model, &v, &couplings);
    model
        .column_coupling_response_into(&v, &mut out, &mut scratch)
        .expect("pivoted response succeeds");
    for row in 0..3 {
        assert_close(out[row], expected[row], 1e-12, "pivoted response");
    }
}

#[test]
fn unified_coupled_response_matches_step_perturbation_and_closes_scalar_solves() {
    let model = coupling_oracle_model();
    let x = DVector::from_row_slice(&[22.0, 19.0]);
    let u = DVector::from_row_slice(&[1.5, -0.5]);
    let v = DVector::from_row_slice(&[0.5, -1.5]);
    let all = [
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 2.0,
            driving_temp_c: 10.0,
        },
        ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 1.5,
            driving_temp_c: 15.0,
        },
        ColumnCoupling {
            state_idx: 1,
            input_col: 1,
            conductance_w_k: 1.0,
            driving_temp_c: 20.0,
        },
        ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: 0.5,
            driving_temp_c: 5.0,
        },
    ];
    let target = ScalarSolveTarget {
        y_target: 3.5,
        output_index: 0,
        input_index: 0,
    };
    for m in 0..=all.len() {
        let couplings = &all[..m];
        let mut scratch = WoodburyScratch::new(2, all.len());
        model
            .factor_column_couplings(couplings, &mut scratch)
            .expect("factor succeeds");
        let mut response = DVector::zeros(2);
        model
            .column_coupling_response_into(&v, &mut response, &mut scratch)
            .expect("response succeeds");
        let expected_response = dense_column_response_integration(&model, &v, couplings);
        for row in 0..2 {
            assert!(
                (response[row] - expected_response[row]).abs() <= 1e-12,
                "m={m} row={row}: response actual={} expected={}",
                response[row],
                expected_response[row]
            );
        }

        let b_col: DVector<f64> = model.b_eff().column(1).into_owned();
        let mut response_b = DVector::zeros(2);
        model
            .column_coupling_response_into(&b_col, &mut response_b, &mut scratch)
            .expect("column response succeeds");
        let mut u_plus = u.clone();
        u_plus[1] += 1.0;
        let mut out_a = DVector::zeros(2);
        let mut out_b = DVector::zeros(2);
        model
            .step_with_column_coupling_into(&x, &u, couplings, &mut scratch, &mut out_a)
            .expect("base step succeeds");
        model
            .step_with_column_coupling_into(&x, &u_plus, couplings, &mut scratch, &mut out_b)
            .expect("perturbed step succeeds");
        for row in 0..2 {
            assert!(
                ((out_b[row] - out_a[row]) - response_b[row]).abs() <= 1e-12,
                "m={m} row={row}: step perturbation does not match response"
            );
        }

        let mut solve = SolveScratch::new(2);
        let solved = model
            .solve_for_scalar_input_column_coupled(
                &x,
                &u,
                target,
                couplings,
                &mut solve,
                &mut scratch,
            )
            .expect("scalar solve succeeds");
        let mut u_solved = u.clone();
        u_solved[0] = solved;
        let mut x_next = DVector::zeros(2);
        model
            .step_with_column_coupling_into(&x, &u_solved, couplings, &mut scratch, &mut x_next)
            .expect("round-trip step succeeds");
        let y = model.output(&x_next, &u_solved)[0];
        assert!(
            (y - target.y_target).abs() <= 1e-9,
            "m={m}: scalar solve closed at {y}, target {}",
            target.y_target
        );
    }
}

fn dense_column_response_integration(
    model: &StateSpaceModel,
    v: &DVector<f64>,
    couplings: &[ColumnCoupling],
) -> DVector<f64> {
    let m = couplings.len();
    if m == 0 {
        return v.clone();
    }
    let mut matrix = DMatrix::<f64>::identity(m, m);
    for k in 0..m {
        for l in 0..m {
            matrix[(k, l)] += couplings[k].conductance_w_k
                * model.b_eff()[(couplings[k].state_idx, couplings[l].input_col)];
        }
    }
    let mut rhs = DVector::zeros(m);
    for k in 0..m {
        rhs[k] = -couplings[k].conductance_w_k * v[couplings[k].state_idx];
    }
    let dq = matrix.lu().solve(&rhs).expect("dense response solves");
    let mut out = v.clone();
    for k in 0..m {
        let col = couplings[k].input_col;
        for row in 0..model.state_dim() {
            out[row] += dq[k] * model.b_eff()[(row, col)];
        }
    }
    out
}
