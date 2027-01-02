//! Multi-zone thermal coupling integration tests.
//!
//! These tests exercise the thermal solver's public API with multi-zone
//! state-space models to verify inter-zone heat transfer direction and
//! steady-state convergence with ideal HVAC.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::boundary_rc::{
    BoundaryInput, ExteriorTarget, LayerInput, TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
    ZoneInput, assemble_building_rc, derive_zone_capacitances, skin_rad_coupling,
};
use hares_envelope::thermal_solver::{
    BoundaryCategory, BoundaryDiagnosticInfo, DoorwayConfig, DoorwayOpenFraction, DrivingTemp,
    ExteriorSurfaceInfo, InfiltrationMethod, NaturalVentilationConfig,
};
use hares_envelope::{
    HumiditySolver, HumiditySolverConfig, IdealCapacityRequest, InteriorLwrMethod,
    InteriorLwrZoneConfig, InteriorSurfaceInfo, OutputMapping, StateSpaceModel, StateSpaceWiring,
    ThermalSolver, ThermalSolverConfig, ThermalSolverError, VentilationRosterUpdate,
};
use hares_physics::film_coefficients::{
    AirFilmBoundaryType, AirFilmFloorOrCeiling, StandardAirFilmBoundary, SurfaceRoughness,
    ZoneLabel, film_resistances, standard_combined_air_film_r,
};
use hares_physics::infiltration::{
    ShieldingClass, TerrainClass, attic_ela_coefficients, terrain_wind_speed_for_class,
};
use hares_physics::units::r_value_ip_to_si;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    DomainSolver, DomainUpdate, EnvironmentState, GridState, PortSlots, SurfaceIrradiance,
    ThermalAccumulator, ThermalCategory, WeatherState, ZoneId, ZoneState,
};
use nalgebra::DMatrix;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const ZONE1: ZoneId = ZoneId(1);
const ZONE2: ZoneId = ZoneId(2);

fn two_zone_env(zone1_temp_c: f64, zone2_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![
            ZoneState {
                id: ZONE1,
                temperature_c: zone1_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            },
            ZoneState {
                id: ZONE2,
                temperature_c: zone2_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            },
        ],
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
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    }
}

/// Build a 2-zone coupled thermal model.
///
/// States: [zone1_air, zone2_air]
/// Inputs: [outdoor_temp, zone1_sensible_gain, zone2_sensible_gain]
///
/// Physics:
///   dT1/dt = -(UA_ext + UA_inter)/C * T1 + UA_inter/C * T2 + UA_ext/C * T_out + Q1/C
///   dT2/dt = UA_inter/C * T1 - (UA_ext + UA_inter)/C * T2 + UA_ext/C * T_out + Q2/C
fn build_two_zone_solver(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    config: ThermalSolverConfig,
) -> ThermalSolver {
    // Realistic residential values derived from BESTEST Case 600 split into 2 zones.
    // BESTEST total envelope UA ≈ 86 W/K; split evenly → 43 W/K per zone to outdoor.
    // Interior partition: ~16 m² drywall wall at R ≈ 0.5 m²·K/W → UA ≈ 32 W/K.
    // Zone thermal mass: BESTEST C ≈ 1,094,000 J/K total; ~547,000 per zone.
    let c = 547_000.0; // J/K per zone
    let ua_inter = 32.0; // W/K inter-zone partition wall
    let ua_ext = 43.0; // W/K per zone to outdoor

    // A_c: 2x2
    let a11 = -(ua_ext + ua_inter) / c;
    let a12 = ua_inter / c;
    let a21 = ua_inter / c;
    let a22 = -(ua_ext + ua_inter) / c;
    let a_c = DMatrix::from_row_slice(2, 2, &[a11, a12, a21, a22]);

    // B_c: 2x3 [outdoor_temp, Q1, Q2]
    let b_c = DMatrix::from_row_slice(
        2,
        3,
        &[
            ua_ext / c,
            1.0 / c,
            0.0, // zone 1: outdoor coupling + sensible gain
            ua_ext / c,
            0.0,
            1.0 / c, // zone 2: outdoor coupling + sensible gain
        ],
    );

    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
        input_to_output: vec![],
    };

    let dt = 60.0;
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("2-zone state-space model must be stable");

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE1, 0), (ZONE2, 1)]),
        zone_output_indices: HashMap::from([(ZONE1, 0), (ZONE2, 1)]),
        zone_sensible_input_indices: HashMap::from([(ZONE1, 1), (ZONE2, 2)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_drivers: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    ThermalSolver::new(model, wiring, config, dt, env, indoor_temp_c)
        .expect("ThermalSolver construction must succeed")
}

fn zero_zone2_gain_model() -> (StateSpaceModel, StateSpaceWiring) {
    let n = 2usize;
    let caps = [300_000.0, 250_000.0];
    let mut a_c = DMatrix::zeros(n, n);
    let mut b_c = DMatrix::zeros(n, n + 1);
    for (i, &c) in caps.iter().enumerate() {
        a_c[(i, i)] = -40.0 / c;
        b_c[(i, 0)] = 40.0 / c;
    }
    b_c[(0, 1)] = 1.0 / caps[0];
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE1, 0), (ZONE2, 1)]),
        zone_output_indices: HashMap::from([(ZONE1, 0), (ZONE2, 1)]),
        zone_sensible_input_indices: HashMap::from([(ZONE1, 1), (ZONE2, 2)]),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: HashMap::from([(ZONE1, caps[0]), (ZONE2, caps[1])]),
        ..Default::default()
    };
    (model, wiring)
}

fn two_zone_ports() -> PortSlots {
    PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZONE1),
            ThermalAccumulator::new(ZONE2),
        ],
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn empty_conditioned_zone_filter_excludes_every_legacy_aggregate_gain() {
    let env = two_zone_env(20.0, 20.0, 10.0);
    let (model, wiring) = zero_zone2_gain_model();
    let config = ThermalSolverConfig {
        multi_zone: true,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver =
        ThermalSolver::new_with_conditioned_zones(model, wiring, config, 60.0, &env, 20.0, &[])
            .expect("an explicitly empty conditioned-zone set is valid for a floating model");
    let mut zone1_gain = ThermalAccumulator::new(ZONE1);
    zone1_gain.add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);
    let ports = PortSlots {
        thermal: vec![zone1_gain, ThermalAccumulator::new(ZONE2)],
        ..Default::default()
    };

    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .expect("the floating model steps");

    let gains = solver.component_gains();
    assert!(
        gains.by_zone.iter().any(|(zone, zone_gains)| *zone == ZONE1
            && (zone_gains.internal_gain_w - 100.0).abs() < 1e-9),
        "the per-zone diagnostic must retain the floating zone's gain"
    );
    assert_eq!(
        gains.internal_gain_w, 0.0,
        "no zone belongs in the legacy conditioned aggregate when the conditioned set is empty"
    );
}

#[test]
fn natural_ventilation_rejects_a_non_primary_zone_configuration() {
    let env = two_zone_env(20.0, 26.0, 10.0);
    let (model, wiring) = zero_zone2_gain_model();
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        natural_ventilation: vec![(ZONE2, NaturalVentilationConfig::from_window_area(1.0))],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let err = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
        .expect_err("only the primary zone may configure natural ventilation in this slice");
    assert!(
        err.to_string().contains("zone 2") && err.to_string().contains("primary indoor zone 1"),
        "error must name the rejected and primary zones: {err}"
    );
}

#[test]
fn multi_zone_aggregate_gains_sum_all_zones() {
    let env = two_zone_env(24.0, 18.0, 5.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        infiltration: vec![
            (ZONE1, InfiltrationMethod::Ach { ach: 0.5 }),
            (ZONE2, InfiltrationMethod::Ach { ach: 0.25 }),
        ],
        ventilation_flow_m3_s: 0.08,
        ventilation: hares_envelope::thermal_solver::MechanicalVentilationParams {
            zone_flow_m3_s: HashMap::from([(ZONE2, 0.04)]),
            ..Default::default()
        },
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 24.0, config);
    let mut ports = two_zone_ports();
    ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::HvacDehumidification);
    ports.thermal[1].add(250.0, 0.0, 0.0, ThermalCategory::HvacDehumidification);
    ports.thermal[0].add(30.0, 0.0, 0.0, ThermalCategory::ResidualIdealHvac);
    ports.thermal[1].add(-40.0, 0.0, 0.0, ThermalCategory::ResidualIdealHvac);
    ports.thermal[0].add(1_000.0, 200.0, 0.0, ThermalCategory::InternalGain);
    ports.thermal[1].add(2_000.0, 400.0, 0.0, ThermalCategory::InternalGain);
    ports.thermal[0].shortwave_gain_w = 50.0;
    ports.thermal[1].shortwave_gain_w = 75.0;

    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .expect("the ventilated multi-zone step resolves");

    let gains = solver.component_gains();
    assert_eq!(gains.hvac_dehumidification_w, 350.0);
    assert_eq!(gains.residual_ideal_hvac_w, -10.0);
    assert_eq!(gains.port_convective_w, 3_340.0);
    assert_eq!(gains.port_radiant_w, 600.0);
    assert_eq!(gains.port_shortwave_w, 125.0);
    let zone_sum: f64 = gains
        .by_zone
        .iter()
        .map(|(_, zone)| zone.infiltration_w + zone.ventilation_w + zone.natural_ventilation_w)
        .sum();
    assert!(
        (gains.combined_airflow_sensible_w - zone_sum).abs() < 1e-9,
        "the aggregate combined airflow gain must cover every zone: aggregate={} W, zone sum={zone_sum} W, primary={} W",
        gains.combined_airflow_sensible_w,
        gains.infiltration_w + gains.ventilation_w + gains.natural_ventilation_w,
    );
}

/// Zone 1 at 25 C, zone 2 at 15 C, connected by a wall. After one step,
/// zone 1 must have cooled and zone 2 must have warmed (heat flows hot to cold).
#[test]
fn test_two_zone_coupled_wall_heat_direction() {
    let t1_init = 25.0;
    let t2_init = 15.0;
    let outdoor = 10.0;

    let env = two_zone_env(t1_init, t2_init, outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = build_two_zone_solver(&env, t1_init, config);

    // initialize_steady_state pins only the configured indoor zone; zone 2 is
    // left to solve by conduction. Override zone 2 to 15°C via restore_state
    // to establish the initial temperature gradient required by this test.
    let mut snap = solver.snapshot_state();
    snap.x[1] = t2_init; // zone 2 state index
    solver.restore_state(&snap).expect("restore must succeed");

    let ports = two_zone_ports();

    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();

    let t1_after = update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == ZONE1)
        .expect("zone 1 must be in output")
        .1;
    let t2_after = update
        .zone_temperatures_c
        .iter()
        .find(|(id, _)| *id == ZONE2)
        .expect("zone 2 must be in output")
        .1;

    assert!(
        t1_after < t1_init,
        "zone 1 (hot) must cool after one step: initial={t1_init}, after={t1_after}"
    );
    assert!(
        t2_after > t2_init,
        "zone 2 (cold) must warm after one step: initial={t2_init}, after={t2_after}"
    );

    // Sanity: both temperatures must still be between outdoor and their initial values
    assert!(
        t1_after > outdoor,
        "zone 1 must remain above outdoor temp: t1={t1_after}, outdoor={outdoor}"
    );
    assert!(
        t2_after < t1_init,
        "zone 2 must remain below zone 1 initial: t2={t2_after}, t1_init={t1_init}"
    );
}

#[test]
fn interzone_partition_convection_is_not_reported_as_internal_mass() {
    let t1_init = 25.0;
    let t2_init = 15.0;
    let outdoor = 10.0;
    let env = two_zone_env(t1_init, t2_init, outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        multi_zone: true,
        boundary_diagnostics: vec![
            BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZONE1,
                ua_w_k: 32.0,
                driving_temp: DrivingTemp::Zone(ZONE2),
                category: BoundaryCategory::InterzonePartition,
                surface_id: None,
            },
            BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZONE2,
                ua_w_k: 32.0,
                driving_temp: DrivingTemp::Zone(ZONE1),
                category: BoundaryCategory::InterzonePartition,
                surface_id: None,
            },
        ],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, t1_init, config);
    let mut snap = solver.snapshot_state();
    snap.x[1] = t2_init;
    solver.restore_state(&snap).expect("restore must succeed");

    let ports = two_zone_ports();
    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .expect("partition-only step resolves");

    let gains = solver.component_gains();
    let zone1 = gains
        .by_zone
        .iter()
        .find(|(id, _)| *id == ZONE1)
        .map(|(_, g)| g)
        .expect("zone 1 gains present");
    let zone2 = gains
        .by_zone
        .iter()
        .find(|(id, _)| *id == ZONE2)
        .map(|(_, g)| g)
        .expect("zone 2 gains present");
    assert_eq!(
        gains.internal_mass_heat_gain_w, 0.0,
        "inter-zone partition flux must not be reported in aggregate internal mass heat gain"
    );
    assert_eq!(
        zone1.internal_mass_heat_gain_w, 0.0,
        "inter-zone partition flux must not be reported in zone 1 internal mass heat gain"
    );
    assert_eq!(
        zone2.internal_mass_heat_gain_w, 0.0,
        "inter-zone partition flux must not be reported in zone 2 internal mass heat gain"
    );
    assert!(
        zone1.interzone_partition_heat_gain_w < 0.0,
        "hot zone 1 must lose heat through the inter-zone partition: {}",
        zone1.interzone_partition_heat_gain_w
    );
    assert!(
        zone2.interzone_partition_heat_gain_w > 0.0,
        "cold zone 2 must gain heat through the inter-zone partition: {}",
        zone2.interzone_partition_heat_gain_w
    );
}

/// Regression: only the configured indoor zone should be pinned during steady-state
/// initialization. Unconditioned zones (attic, garage) must solve by conduction.
///
/// If `initialize_steady_state` pinned ALL zone states, an unconditioned zone
/// initialised at outdoor temperature would clamp the conditioned zone's
/// ceiling/shared-wall boundary to outdoor, inflating the step-0 ideal-capacity
/// back-solve far above the true heating load (ASHRAE Fundamentals 2021 Ch. 18).
///
/// Observed before fix on `cz5a_minisplit_gas_wh`: 15.6 kW vs OCHRE 9.25 kW.
#[test]
fn initialize_steady_state_pins_only_configured_indoor_zone() {
    // Hot indoor (zone 1) at 22 C, unconditioned (zone 2) untouched at outdoor
    // (-20 C). With the bug, both would be pinned and zone 2's steady state
    // would be -20 C exactly. With the fix, zone 2 solves by conduction and
    // lands between zone 1 and outdoor.
    let indoor_setpoint = 22.0;
    let outdoor = -20.0;

    let env = two_zone_env(indoor_setpoint, outdoor, outdoor);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let solver = build_two_zone_solver(&env, indoor_setpoint, config);

    let snap = solver.snapshot_state();

    // Zone 1 (conditioned) must be pinned at the setpoint.
    assert!(
        (snap.x[0] - indoor_setpoint).abs() < 1e-6,
        "zone 1 (conditioned) must be pinned at setpoint: expected {indoor_setpoint}, got {}",
        snap.x[0]
    );

    // Zone 2 (unconditioned) must solve by conduction -- strictly between
    // outdoor and indoor, not pinned to either endpoint.
    //
    // Analytical expectation from the 2-zone model's steady state with zone 1
    // pinned at T1:
    //   0 = a21·T1 + a22·T2 + (UA_ext/C)·T_out
    //   T2 = (UA_inter·T1 + UA_ext·T_out) / (UA_ext + UA_inter)
    //       = (32·22 + 43·(-20)) / 75 = (704 - 860) / 75 = -2.08 C
    let ua_inter: f64 = 32.0;
    let ua_ext: f64 = 43.0;
    let expected_zone2 = (ua_inter * indoor_setpoint + ua_ext * outdoor) / (ua_ext + ua_inter);
    assert!(
        (snap.x[1] - expected_zone2).abs() < 1e-3,
        "zone 2 (unconditioned) must solve by conduction: expected {expected_zone2}, got {}",
        snap.x[1]
    );
    assert!(
        snap.x[1] > outdoor + 1.0,
        "zone 2 must be materially warmer than outdoor (conduction from zone 1): zone2={}, outdoor={outdoor}",
        snap.x[1]
    );
    assert!(
        snap.x[1] < indoor_setpoint - 1.0,
        "zone 2 must be cooler than conditioned zone (heat flows outward): zone2={}, indoor={indoor_setpoint}",
        snap.x[1]
    );
}

// ---------------------------------------------------------------------------
// Regression: apply_port_radiant_inputs must iterate all zones, not only the
// configured indoor_zone_id.
//
// Pre-fix bug: `apply_port_radiant_inputs` hard-coded the indoor zone when
// summing radiant gains and when looking up surface config, so equipment in
// non-indoor zones had its radiant fraction silently dropped — it never
// reached any surface input index or the zone air fallback node.
// ---------------------------------------------------------------------------

/// A radiant-emitting load in a non-indoor zone must deliver its radiant
/// fraction to the surface nodes (or zone air fallback) of that zone.
///
/// Setup:
///   - ZONE1 = indoor (conditioned, no equipment this step)
///   - ZONE2 = basement (non-indoor, hosts a 100 W heater with 40% radiant)
///   - The solver has an InteriorLwrZoneConfig for ZONE2 with one opaque
///     surface whose input_index=2 and radiation_frac=1.0.
///   - u[2] is the ZONE2 surface heat-gain input.
///
/// After one call to build_input_vector (via zone_sensible_breakdown_debug
/// or, more directly, by inspecting last_u after resolve), u[2] must be
/// non-zero (== 40 W distributed to the ZONE2 surface).
///
/// With the bug, u[2] == 0.0 because the radiant path never visits ZONE2.
/// Fix pending on ticket 091 — will stop panicking when apply_port_radiant_inputs
/// routes radiant gains to non-indoor zones.
#[test]
fn radiant_port_in_non_indoor_zone_reaches_zone_surface() {
    // -----------------------------------------------------------------------
    // Build a 2-zone model.
    //
    // States: [T_zone1, T_zone2_surf, T_zone2_air]   (3 states)
    // Inputs: [T_outdoor, Q_zone1_air, Q_zone2_surf, Q_zone2_air]  (4 inputs)
    //
    // For this test we only care that the radiant path injects into
    // Q_zone2_surf (input index 2).  The A/B matrices can be simple identity
    // decays; physics accuracy is not the point here.
    // -----------------------------------------------------------------------
    let c = 500_000.0_f64;
    let r = 2.0_f64;
    let decay = -1.0 / (r * c);

    // 3-state diagonal decay; no inter-state coupling needed.
    let a_c = DMatrix::from_diagonal(&nalgebra::DVector::from_row_slice(&[decay, decay, decay]));

    // B_c rows: each state driven by one input:
    //   state 0 (zone1 air)   <- input 0 (T_out) and input 1 (Q_zone1)
    //   state 1 (zone2 surf)  <- input 2 (Q_zone2_surf)
    //   state 2 (zone2 air)   <- input 3 (Q_zone2_air)
    let b_c = DMatrix::from_row_slice(
        3,
        4,
        &[
            1.0 / (r * c),
            1.0 / c,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0 / c,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0 / c,
        ],
    );

    // OutputMapping tuples are (output_index, node_index, coeff).
    // output 0 <- state 0 (zone1 air), output 1 <- state 2 (zone2 air)
    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(0, 0, 1.0), (1, 2, 1.0)],
        input_to_output: vec![],
    };

    let dt = 60.0;
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("3-state model must be stable");

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE1, 0), (ZONE2, 2)]),
        zone_output_indices: HashMap::from([(ZONE1, 0), (ZONE2, 1)]),
        // zone1 air uses input 1; zone2 air uses input 3 (convective fallback)
        zone_sensible_input_indices: HashMap::from([(ZONE1, 1), (ZONE2, 3)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_drivers: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    // ZONE2 has one opaque surface: state_index=1 (zone2 surf), input_index=2.
    // radiation_frac=1.0 means all radiant gain goes to the surface RC node.
    let zone2_lwr = InteriorLwrZoneConfig {
        zone_id: ZONE2,
        surfaces: vec![InteriorSurfaceInfo {
            state_index: 1,
            input_index: 2,
            area_m2: 20.0,
            azimuth_deg: 180.0,
            tilt_deg: 90.0,
            emissivity: 0.90,
            radiation_frac: 1.0,
            rad_res_k_w: 0.0,
            solar_absorptance: 0.90,
            is_floor: false,
            driving_temp: None,
        }],
        scriptf: None,
    };

    let env = two_zone_env(20.0, 15.0, 0.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        interior_lwr_zones: vec![zone2_lwr],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = ThermalSolver::new(model, wiring, config, dt, &env, 20.0)
        .expect("solver construction must succeed");

    // Equipment in ZONE2: 100 W total sensible, 40% radiant (40 W), 60% convective (60 W).
    let radiant_w = 40.0_f64;
    let convective_w = 60.0_f64;
    let mut acc_zone2 = ThermalAccumulator::new(ZONE2);
    acc_zone2.add(
        convective_w,
        radiant_w,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );

    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE1), acc_zone2],
        ..Default::default()
    };

    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();

    // After the step, last_u[2] must contain the radiant gain routed to the
    // ZONE2 surface.  With the bug it is 0.0 — the radiant path never visits ZONE2.
    let last_u = solver.last_u_debug();
    let zone2_surface_input = last_u[2];

    assert!(
        zone2_surface_input > 0.0,
        "ticket 091 regression: ZONE2 surface input (u[2]) should receive radiant gain \
         but got {zone2_surface_input:.3} W; apply_port_radiant_inputs silently drops \
         radiant gains from non-indoor zones"
    );
    assert!(
        (zone2_surface_input - radiant_w).abs() < 1.0,
        "ZONE2 surface should receive ~{radiant_w} W radiant gain, got {zone2_surface_input:.3} W"
    );

    // Convective sensible in ZONE2 air (input 3) must also be non-zero.
    let zone2_air_input = last_u[3];
    assert!(
        zone2_air_input > 0.0,
        "ZONE2 air input (u[3]) should receive convective fraction but got {zone2_air_input:.3} W"
    );
}

// ---------------------------------------------------------------------------
// Ticket 107 regression: bounds-safe access in distribute_radiant_lwr_surfaces
//
// The ticket claimed that `u[surface.input_index]` in the radiant distribution
// hot loop panics when `input_index >= u.len()` with no domain-meaningful error.
//
// Audit finding: the claimed bare `u[surface.input_index]` was never present in
// the code.  The actual implementation at ports.rs:103-105 has always been:
//
//   if s.input_index < u.len() {
//       u[s.input_index] += q * s.radiation_frac;
//   }
//
// This test verifies (and documents) the safe behaviour: a surface whose
// input_index is out of bounds for the input vector is silently skipped and
// its radiant share falls back to zone air rather than panicking.
// ---------------------------------------------------------------------------

/// Ticket 107 — out-of-range input_index in radiant distribution is safe.
///
/// Constructs a solver whose `InteriorLwrZoneConfig` contains a surface with
/// `input_index = 99` but the input vector has only 2 columns.  The radiant
/// gain for that surface should be silently routed to the zone air node rather
/// than panicking.
///
/// This test PASSES with the current implementation (the bug described in the
/// ticket is not present).  It acts as a regression guard preventing anyone from
/// replacing the guarded access with a raw slice index.
#[test]
fn oob_input_index_in_radiant_lwr_distribution_does_not_panic() {
    use hares_envelope::{
        InteriorLwrZoneConfig, InteriorSurfaceInfo, OutputMapping, StateSpaceModel,
        StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
    };
    use hares_types::{PortSlots, ThermalAccumulator};

    // 1-state, 3-input model: [T_out, Q_zone1, Q_zone2].
    // Input vector len = 3 throughout.
    let a_c = nalgebra::DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
    let b_c = nalgebra::DMatrix::from_row_slice(
        1,
        3,
        &[1.0 / (2.0 * 50_000.0), 1.0 / 50_000.0, 1.0 / 50_000.0],
    );
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE1, 0)]),
        zone_output_indices: HashMap::from([(ZONE1, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE1, 1), (ZONE2, 2)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_drivers: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    // Surface with input_index = 99, but u.len() == 2 at runtime.
    // The bounds check at ports.rs:103 should skip this surface; radiant
    // gain falls back to the zone air convective bucket (input 1).
    let bad_surface = InteriorSurfaceInfo {
        state_index: 0,
        input_index: 99, // deliberately out of bounds for a 2-input vector
        area_m2: 15.0,
        azimuth_deg: 180.0,
        tilt_deg: 90.0,
        emissivity: 0.90,
        radiation_frac: 1.0,
        rad_res_k_w: 0.0,
        solar_absorptance: 0.90,
        is_floor: false,
        driving_temp: None,
    };

    let lwr_zone = InteriorLwrZoneConfig {
        zone_id: ZONE1,
        surfaces: vec![bad_surface],
        scriptf: None,
    };

    let env = two_zone_env(20.0, 15.0, 0.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        interior_lwr_zones: vec![lwr_zone],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
        .expect("solver construction must succeed");

    let radiant_w = 50.0_f64;
    let mut acc = ThermalAccumulator::new(ZONE1);
    acc.add(
        0.0,
        radiant_w,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );

    let ports = PortSlots {
        thermal: vec![acc],
        ..Default::default()
    };

    // Must NOT panic (the bug the ticket described would panic here).
    solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();

    // The key property: no panic occurred.  The OOB surface's share was
    // silently dropped (it cannot reach input 99, and radiation_frac=1.0
    // means zero residual reaches air_from_radiant either).  The test
    // documents the current silent-drop behaviour — ticket 107 proposed
    // converting this into a loud constructor error instead (which is NOT
    // yet implemented; see "Not Legitimate" verdict in audit section).
    let last_u = solver.last_u_debug();
    // u[99] is obviously inaccessible; verify u vector length stayed at 3.
    assert_eq!(
        last_u.len(),
        3,
        "input vector must still have length 3 after step with OOB surface"
    );
    // No panic == the critical assertion: execution reached this line.
}

// ---------------------------------------------------------------------------
// Vented-attic steady state against independent EnergyPlus/ASHRAE balances
// ---------------------------------------------------------------------------

const ATTIC_ZONE: ZoneId = ZoneId(2);

/// BEopt roof area: 670.8204 ft2.
const ATTIC_ROOF_AREA_M2: f64 = 670.8204 * 0.092_903_04;
/// BEopt ceiling area: 1200 ft2.
const ATTIC_CEILING_AREA_M2: f64 = 1200.0 * 0.092_903_04;
/// BEopt conditioned volume: 9600 ft3.
const ATTIC_CONDITIONED_VOLUME_M3: f64 = 9600.0 * 0.028_316_846_592;
/// Eave height of the 8 ft wall.
const ATTIC_WALLS_TOP_M: f64 = 2.4384;
/// Gable rise of the 7.5 ft attic.
const ATTIC_RISE_M: f64 = 2.286;
/// Gable-roof attic volume: half the ceiling footprint times the ridge rise.
const ATTIC_VOLUME_M3: f64 = 0.5 * ATTIC_CEILING_AREA_M2 * ATTIC_RISE_M;
/// BEopt cooling setpoint: 76 F.
const ATTIC_TARGET_CONDITIONED_C: f64 = (76.0 - 32.0) * 5.0 / 9.0;
/// Denver TMY3 EPW 2019-07-15 hour 13 dry-bulb temperature.
const ATTIC_OUTDOOR_C: f64 = 33.9;
/// Denver site pressure [Pa].
const ATTIC_PRESSURE_PA: f64 = 83_600.0;
/// Denver EPW 2019-07-15 hour 13 humidity ratio from 17% relative humidity.
const ATTIC_HUMIDITY_RATIO: f64 = 0.006_767;
/// Denver EPW 2019-07-15 hour 13 wind speed [m/s] and direction [deg].
const ATTIC_WIND_M_S: f64 = 3.1;
const ATTIC_WIND_DIR_DEG: f64 = 110.0;
/// Denver EPW 2019-07-15 hour 13 horizontal infrared irradiance [W/m2].
const ATTIC_HORIZONTAL_IR_W_M2: f64 = 412.0;
/// Controlled plane-of-array irradiance on both roof slopes [W/m2].
const ATTIC_POA_W_M2: f64 = 946.0;
const ATTIC_ABSORPTANCE: f64 = 0.85;
const ATTIC_EMISSIVITY: f64 = 0.91;
/// Attic ventilation SLA from the BEopt descriptor.
const ATTIC_SLA: f64 = 0.00333;
/// Annual Denver weather averages feeding the static baseline exterior film.
const ATTIC_ANNUAL_WIND_M_S: f64 = 3.916_530;
const ATTIC_ANNUAL_AMBIENT_C: f64 = 10.1;
const ATTIC_ANNUAL_GROUND_C: f64 = 10.0;
/// The production 1-minute condition-oracle step, the operating step this
/// fixture's infiltration balance is checked at.
const ATTIC_STEP_S: f64 = 60.0;
/// Hard cap on the steady-state march; well above the fixture's convergence.
const ATTIC_MAX_STEPS: usize = 100_000;

fn attic_tilt_deg() -> f64 {
    libm::atan(6.0 / 12.0).to_degrees()
}

/// OpenStudio-HPXML pitched-roof centroid height above grade: the wall top
/// plus half the gable rise at the roof's plan centroid.
fn attic_roof_centroid_m() -> f64 {
    let tilt = attic_tilt_deg().to_radians();
    ATTIC_WALLS_TOP_M + 0.5 * libm::sin(tilt) * libm::sqrt(ATTIC_ROOF_AREA_M2)
}

fn attic_sky_temp_c() -> f64 {
    const SIGMA: f64 = 5.670_374_419e-8;
    libm::pow(ATTIC_HORIZONTAL_IR_W_M2 / SIGMA, 0.25) - 273.15
}

/// Roof material resistance: the BEopt declared assembly R minus the
/// OpenStudio-HPXML standard combined roof air films.
fn attic_roof_r_mat_m2_k_w() -> f64 {
    let tilt_deg = attic_tilt_deg();
    let standard = standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type: AirFilmBoundaryType::Roof,
        tilt_deg,
        floor_or_ceiling: None,
        exterior_adjacent: true,
    });
    r_value_ip_to_si(2.194) - standard
}

/// Ceiling material resistance: the BEopt declared assembly R minus the
/// OpenStudio-HPXML standard combined ceiling air films.
fn attic_ceiling_r_mat_m2_k_w() -> f64 {
    let standard = standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type: AirFilmBoundaryType::Floor,
        tilt_deg: 0.0,
        floor_or_ceiling: Some(AirFilmFloorOrCeiling::Ceiling),
        exterior_adjacent: false,
    });
    r_value_ip_to_si(31.261) - standard
}

fn attic_env(wind_dir_deg: f64) -> EnvironmentState {
    let mut env = two_zone_env(
        ATTIC_TARGET_CONDITIONED_C,
        ATTIC_OUTDOOR_C + 5.0,
        ATTIC_OUTDOOR_C,
    );
    env.zones[1].volume_m3 = ATTIC_VOLUME_M3;
    env.zones[0].volume_m3 = ATTIC_CONDITIONED_VOLUME_M3;
    env.weather.outdoor_humidity_ratio = ATTIC_HUMIDITY_RATIO;
    env.weather.pressure_kpa = ATTIC_PRESSURE_PA / 1000.0;
    env.weather.wind_speed_m_s = ATTIC_WIND_M_S;
    env.weather.wind_dir_deg = wind_dir_deg;
    env.weather.sky_temp_c = attic_sky_temp_c();
    env.weather.solar_irradiance = vec![
        SurfaceIrradiance {
            surface_id: 10,
            direct_w_m2: ATTIC_POA_W_M2,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        },
        SurfaceIrradiance {
            surface_id: 11,
            direct_w_m2: ATTIC_POA_W_M2,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        },
    ];
    env
}

struct AtticSteadyState {
    t_attic_c: f64,
    t_conditioned_c: f64,
}

/// Builds the real assembled 2-zone conditioned + vented-attic network and
/// marches it to steady state with the conditioned zone held on its cooling
/// setpoint by `solve_ideal_capacity_for_target`.
fn run_attic_steady_state(
    wind_dir_deg: f64,
    local_wind_factor: f64,
    roof_azimuths_deg: &[f64],
    dt_s: f64,
    use_ela_infiltration: bool,
) -> AtticSteadyState {
    run_attic_steady_state_with_conditioned_ach(
        wind_dir_deg,
        local_wind_factor,
        roof_azimuths_deg,
        dt_s,
        use_ela_infiltration,
        0.0,
    )
}

fn run_attic_steady_state_with_conditioned_ach(
    wind_dir_deg: f64,
    local_wind_factor: f64,
    roof_azimuths_deg: &[f64],
    dt_s: f64,
    use_ela_infiltration: bool,
    conditioned_ach: f64,
) -> AtticSteadyState {
    let tilt_deg = attic_tilt_deg();
    let r_mat_roof = attic_roof_r_mat_m2_k_w();
    let r_mat_ceiling = attic_ceiling_r_mat_m2_k_w();
    let (r_film_roof_int, r_film_roof_ext) = film_resistances(
        tilt_deg,
        ZoneLabel::Attic,
        ZoneLabel::Outdoor,
        ATTIC_ANNUAL_WIND_M_S * local_wind_factor,
        ATTIC_ANNUAL_GROUND_C,
        ATTIC_ANNUAL_AMBIENT_C,
        SurfaceRoughness::VeryRough,
    );
    let (r_film_ceil_attic, r_film_ceil_conditioned) = film_resistances(
        0.0,
        ZoneLabel::Attic,
        ZoneLabel::Conditioned,
        0.0,
        ATTIC_ANNUAL_GROUND_C,
        ATTIC_ANNUAL_AMBIENT_C,
        SurfaceRoughness::Rough,
    );

    let zone_caps = derive_zone_capacitances(
        &[
            ZoneInput {
                floor_area_m2: Some(ATTIC_CEILING_AREA_M2),
                volume_m3: Some(ATTIC_CONDITIONED_VOLUME_M3),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(ATTIC_CEILING_AREA_M2),
                volume_m3: Some(ATTIC_VOLUME_M3),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ],
        ATTIC_PRESSURE_PA,
    )
    .expect("attic zone capacitances");

    let roof_layer = LayerInput {
        thickness_m: 0.10,
        conductivity_w_m_k: 0.10 / r_mat_roof,
        density_kg_m3: 500.0,
        specific_heat_j_kg_k: 1000.0,
        area_m2: ATTIC_ROOF_AREA_M2,
    };
    let ceiling_layer = LayerInput {
        thickness_m: 0.20,
        conductivity_w_m_k: 0.20 / r_mat_ceiling,
        density_kg_m3: 20.0,
        specific_heat_j_kg_k: 840.0,
        area_m2: ATTIC_CEILING_AREA_M2,
    };

    let mut boundaries: Vec<BoundaryInput> = roof_azimuths_deg
        .iter()
        .map(|_| BoundaryInput {
            area_m2: ATTIC_ROOF_AREA_M2,
            interior_zone_idx: 1,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![roof_layer.clone()],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: r_film_roof_int,
            r_film_exterior_m2_k_w: r_film_roof_ext,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: ATTIC_EMISSIVITY,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        })
        .collect();
    boundaries.push(BoundaryInput {
        area_m2: ATTIC_CEILING_AREA_M2,
        interior_zone_idx: 1,
        exterior: ExteriorTarget::Zone(0),
        material_layers: vec![ceiling_layer],
        precomputed_rc: Vec::new(),
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 0.0,
        r_film_interior_m2_k_w: r_film_ceil_attic,
        r_film_exterior_m2_k_w: r_film_ceil_conditioned,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    });

    let (rc, diag) = assemble_building_rc(&boundaries, 2, &zone_caps, InteriorLwrMethod::ScriptF)
        .expect("attic RC assembly");

    let n_states = rc.a_c.nrows();
    let n_ext = rc.n_ext;
    let outdoor_col = rc.outdoor_col.expect("outdoor driving column");
    let zone_state_rows = rc.zone_state_rows.clone();
    let n_roofs = roof_azimuths_deg.len();
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_ext + n_roofs + 2);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }

    let mut surfaces = Vec::with_capacity(n_roofs);
    for (roof_idx, &azimuth_deg) in roof_azimuths_deg.iter().enumerate() {
        let outer_node = rc.layer_info[&roof_idx].outer_node;
        let outer_state_row = rc.node_index[&outer_node];
        let c_outer = rc.node_capacitances[&outer_node];
        let injection_col = n_ext + roof_idx;
        b_c[(outer_state_row, injection_col)] = 1.0 / c_outer;
        let r_outer_half = diag.boundaries[roof_idx]
            .r_outer_half_m2_k_w
            .expect("roof outer half resistance");
        let coupling = skin_rad_coupling(r_film_roof_ext, r_outer_half, ATTIC_ROOF_AREA_M2)
            .expect("roof skin coupling");
        surfaces.push(ExteriorSurfaceInfo {
            surface_id: 10 + roof_idx as u32,
            state_index: outer_state_row,
            input_index: injection_col,
            area_m2: ATTIC_ROOF_AREA_M2,
            emissivity: ATTIC_EMISSIVITY,
            tilt_deg,
            azimuth_deg,
            rad_frac: coupling.rad_frac,
            rad_res_k_w: coupling.rad_res_k_w,
            local_wind_factor,
            roughness_factor: SurfaceRoughness::VeryRough.factor(),
            baseline_conductance_w_k: ATTIC_ROOF_AREA_M2 / r_film_roof_ext,
            absorptance: ATTIC_ABSORPTANCE,
            boundary_category: Some(BoundaryCategory::Roof),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / r_film_roof_ext,
            sky_dome_factor: 1.0,
        });
    }

    let conditioned_input_col = n_ext + n_roofs;
    let attic_input_col = conditioned_input_col + 1;
    b_c[(zone_state_rows[0], conditioned_input_col)] = 1.0 / zone_caps[0];
    b_c[(zone_state_rows[1], attic_input_col)] = 1.0 / zone_caps[1];
    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(zone_state_rows[0], 0, 1.0), (zone_state_rows[1], 1, 1.0)],
        input_to_output: Vec::new(),
    };
    let model =
        StateSpaceModel::from_continuous(&rc.a_c, &b_c, dt_s, &mapping).expect("attic model");

    let mut wiring = StateSpaceWiring::default();
    wiring.zone_state_indices.insert(ZONE1, zone_state_rows[0]);
    wiring
        .zone_state_indices
        .insert(ATTIC_ZONE, zone_state_rows[1]);
    wiring.zone_output_indices.insert(ZONE1, 0);
    wiring.zone_output_indices.insert(ATTIC_ZONE, 1);
    wiring
        .zone_sensible_input_indices
        .insert(ZONE1, conditioned_input_col);
    wiring
        .zone_sensible_input_indices
        .insert(ATTIC_ZONE, attic_input_col);
    wiring.outdoor_temp_input_indices = vec![outdoor_col];
    wiring.node_capacitances = rc.node_capacitances.clone();

    let mut infiltration = if use_ela_infiltration {
        let (stack_coeff, wind_coeff) = attic_ela_coefficients(
            ATTIC_RISE_M,
            ATTIC_WALLS_TOP_M,
            ShieldingClass::Normal,
            TerrainClass::Suburban,
        )
        .expect("attic ELA coefficients");
        vec![(
            ATTIC_ZONE,
            InfiltrationMethod::Ela {
                ela_m2: ATTIC_SLA * ATTIC_CEILING_AREA_M2,
                stack_coeff,
                wind_coeff,
            },
        )]
    } else {
        Vec::new()
    };
    if conditioned_ach > 0.0 {
        infiltration.push((
            ZONE1,
            InfiltrationMethod::Ach {
                ach: conditioned_ach,
            },
        ));
    }
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        exterior_surfaces: surfaces,
        infiltration,
        ..ThermalSolverConfig::new(ZONE1)
    };

    let mut env = attic_env(wind_dir_deg);
    env.time_res = chrono::Duration::seconds(dt_s as i64);
    let mut solver = ThermalSolver::new(
        model,
        wiring,
        config,
        dt_s,
        &env,
        ATTIC_TARGET_CONDITIONED_C,
    )
    .expect("attic solver");

    let mut update = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    let mut t_attic_prev = env.zones[1].temperature_c;
    let mut calm_steps = 0usize;
    for _ in 0..ATTIC_MAX_STEPS {
        let passive_ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZONE1),
                ThermalAccumulator::new(ATTIC_ZONE),
            ],
            ..Default::default()
        };
        solver
            .prepare_inputs(&passive_ports, &env)
            .expect("attic prepare");
        let capacity_w = solver.solve_ideal_capacity_for_target(ZONE1, ATTIC_TARGET_CONDITIONED_C);
        let category = if capacity_w > 0.0 {
            ThermalCategory::HvacHeating
        } else {
            ThermalCategory::HvacCooling
        };
        let mut conditioned = ThermalAccumulator::new(ZONE1);
        conditioned.add(capacity_w, 0.0, 0.0, category);
        let ports = PortSlots {
            thermal: vec![conditioned, ThermalAccumulator::new(ATTIC_ZONE)],
            ..Default::default()
        };
        solver
            .integrate(&ports, &env, &mut update)
            .expect("attic integrate");
        let zone_temp = |zone: ZoneId| -> f64 {
            update
                .zone_temperatures_c
                .iter()
                .find(|(id, _)| *id == zone)
                .map(|(_, t)| *t)
                .expect("zone temperature present in the update")
        };
        let t_conditioned_c = zone_temp(ZONE1);
        let t_attic_c = zone_temp(ATTIC_ZONE);
        env.zones[0].temperature_c = t_conditioned_c;
        env.zones[1].temperature_c = t_attic_c;
        if (t_attic_c - t_attic_prev).abs() < 1e-9 {
            calm_steps += 1;
            if calm_steps >= 5 {
                return AtticSteadyState {
                    t_attic_c,
                    t_conditioned_c,
                };
            }
        } else {
            calm_steps = 0;
        }
        t_attic_prev = t_attic_c;
    }
    panic!(
        "attic steady state did not converge within {ATTIC_MAX_STEPS} steps at dt={dt_s} s \
         (last attic temperature {t_attic_prev} C)"
    );
}

/// Independent primary-equation steady-state model of the attic fixture.
/// Every expected value is recomputed here from the EnergyPlus/ASHRAE
/// correlations rather than from the production helpers under test.
struct AtticBalanceModel {
    cos_tilt: f64,
    abs_cos_tilt: f64,
    f_sky: f64,
    beta: f64,
    sky_temp_c: f64,
    r_mat_roof_m2_k_w: f64,
    r_film_roof_int_m2_k_w: f64,
    r_mat_ceiling_m2_k_w: f64,
    r_film_ceiling_m2_k_w: f64,
    local_wind_factor: f64,
    wind_dir_deg: f64,
    roof_azimuths_deg: Vec<f64>,
    rho_kg_m3: f64,
    stack_coeff: f64,
    wind_coeff: f64,
    ela_m2: f64,
    use_ela_infiltration: bool,
}

struct AtticAnalyticSolution {
    t_skin_c: Vec<f64>,
    t_attic_c: f64,
}

fn fourth_power(x: f64) -> f64 {
    let x2 = x * x;
    x2 * x2
}

impl AtticBalanceModel {
    fn new(
        local_wind_factor: f64,
        wind_dir_deg: f64,
        roof_azimuths_deg: &[f64],
        use_ela_infiltration: bool,
    ) -> Self {
        let tilt_deg = attic_tilt_deg();
        let cos_tilt = libm::cos(tilt_deg.to_radians());
        let f_sky = 0.5 * (1.0 + cos_tilt);
        let beta = libm::sqrt(f_sky);

        // Walker-Wilson (1998) vented-attic ELA: 0.75 horizontal leakage
        // fraction, normal shielding (0.5/3), suburban Sherman-Grimsrud
        // terrain factor at the attic centroid height.
        let neutral_level = 0.5_f64;
        let horizontal_fraction = 0.75_f64;
        let stack_shape = (2.0 / 3.0)
            * (1.0 + horizontal_fraction / 2.0)
            * libm::sqrt(2.0 * neutral_level * (1.0 - neutral_level))
            / (libm::sqrt(neutral_level) + libm::sqrt(1.0 - neutral_level));
        let stack_coeff = stack_shape * stack_shape * 9.806_65 * ATTIC_RISE_M / 296.15 * 1e-2;
        let height_ft = (ATTIC_RISE_M + ATTIC_WALLS_TOP_M) / 0.3048;
        let terrain_factor = 0.67 * libm::pow(height_ft / 32.8, 0.25);
        let wind_shape =
            (0.5 / 3.0) * libm::pow(1.0 - horizontal_fraction, 1.0 / 3.0) * terrain_factor;
        let wind_coeff = wind_shape * wind_shape / 100.0;

        // ASHRAE HoF 2021 Ch. 1 Eq. 28 dry-air-basis moist-air density.
        let rho_kg_m3 = ATTIC_PRESSURE_PA
            / (287.058 * (ATTIC_OUTDOOR_C + 273.15) * (1.0 + 1.607_858 * ATTIC_HUMIDITY_RATIO));

        Self {
            cos_tilt,
            abs_cos_tilt: cos_tilt.abs(),
            f_sky,
            beta,
            sky_temp_c: attic_sky_temp_c(),
            r_mat_roof_m2_k_w: attic_roof_r_mat_m2_k_w(),
            r_film_roof_int_m2_k_w: 1.0 / 3.870,
            r_mat_ceiling_m2_k_w: attic_ceiling_r_mat_m2_k_w(),
            r_film_ceiling_m2_k_w: 1.0 / 4.040,
            local_wind_factor,
            wind_dir_deg,
            roof_azimuths_deg: roof_azimuths_deg.to_vec(),
            rho_kg_m3,
            stack_coeff,
            wind_coeff,
            ela_m2: ATTIC_SLA * ATTIC_CEILING_AREA_M2,
            use_ela_infiltration,
        }
    }

    fn infiltration_flow_m3_s(&self, t_attic_c: f64) -> f64 {
        let ela_cm2 = self.ela_m2 * 1e4;
        let driver = (self.stack_coeff * (ATTIC_OUTDOOR_C - t_attic_c).abs()
            + self.wind_coeff * ATTIC_WIND_M_S * ATTIC_WIND_M_S)
            .max(0.0);
        ela_cm2 * 0.001 * libm::sqrt(driver)
    }

    /// MoWITT smooth forced convection: `3.26 V^0.89` windward (incidence at
    /// most 90.001 deg) and `3.55 V^0.617` leeward, at the local wind speed.
    fn exterior_forced_h(&self, azimuth_deg: f64) -> f64 {
        let local_wind = ATTIC_WIND_M_S * self.local_wind_factor;
        if local_wind <= 0.0 {
            return 0.0;
        }
        let raw_diff = (self.wind_dir_deg - azimuth_deg).abs() % 360.0;
        let incidence = if raw_diff > 180.0 {
            360.0 - raw_diff
        } else {
            raw_diff
        };
        let windward = self.abs_cos_tilt >= 0.98 || incidence <= 90.001;
        if windward {
            3.26 * libm::pow(local_wind, 0.89)
        } else {
            3.55 * libm::pow(local_wind, 0.617)
        }
    }

    /// TARP natural convection plus the roughness-scaled MoWITT forced term,
    /// `h_natural + r_f * (sqrt(h_natural^2 + h_forced^2) - h_natural)`.
    fn exterior_convection_h(&self, t_surface_c: f64, azimuth_deg: f64) -> f64 {
        let forced_h = self.exterior_forced_h(azimuth_deg);
        let delta_t = t_surface_c - ATTIC_OUTDOOR_C;
        let cbrt_delta = if delta_t == 0.0 {
            0.0
        } else {
            libm::pow(delta_t.abs(), 1.0 / 3.0)
        };
        let above_hotter = delta_t * self.cos_tilt > 0.0;
        let h_natural = if above_hotter {
            9.482 * cbrt_delta / (7.238 - self.abs_cos_tilt)
        } else {
            1.810 * cbrt_delta / (1.382 + self.abs_cos_tilt)
        };
        let h_smooth = libm::sqrt(h_natural * h_natural + forced_h * forced_h);
        h_natural + 2.17 * (h_smooth - h_natural)
    }

    /// Outside-face balance [W]: absorbed solar plus net longwave and
    /// convection gains equal the conduction into the material stack.
    fn roof_balance_w(&self, t_surface_c: f64, t_attic_c: f64, azimuth_deg: f64) -> f64 {
        const SIGMA: f64 = 5.670_374_419e-8;
        let t_surface_k = t_surface_c + 273.15;
        let t_air_k = ATTIC_OUTDOOR_C + 273.15;
        let t_sky_k = self.sky_temp_c + 273.15;
        let solar_w = ATTIC_ABSORPTANCE * ATTIC_POA_W_M2 * ATTIC_ROOF_AREA_M2;
        let lwr_w = ATTIC_EMISSIVITY
            * SIGMA
            * ATTIC_ROOF_AREA_M2
            * ((1.0 - self.beta * self.f_sky) * fourth_power(t_air_k)
                + self.beta * self.f_sky * fourth_power(t_sky_k)
                - fourth_power(t_surface_k));
        let convection_w = self.exterior_convection_h(t_surface_c, azimuth_deg)
            * ATTIC_ROOF_AREA_M2
            * (ATTIC_OUTDOOR_C - t_surface_c);
        let conduction_w = ATTIC_ROOF_AREA_M2 * (t_surface_c - t_attic_c)
            / (self.r_mat_roof_m2_k_w + self.r_film_roof_int_m2_k_w);
        solar_w + lwr_w + convection_w - conduction_w
    }

    fn roof_skin_c(&self, t_attic_c: f64, azimuth_deg: f64) -> f64 {
        let mut lo = ATTIC_OUTDOOR_C - 100.0;
        let mut hi = 200.0;
        let mut f_lo = self.roof_balance_w(lo, t_attic_c, azimuth_deg);
        let f_hi = self.roof_balance_w(hi, t_attic_c, azimuth_deg);
        assert!(
            f_lo * f_hi < 0.0,
            "independent roof skin balance must bracket a root: \
             f({lo})={f_lo}, f({hi})={f_hi}"
        );
        for _ in 0..128 {
            let mid = 0.5 * (lo + hi);
            let f_mid = self.roof_balance_w(mid, t_attic_c, azimuth_deg);
            if f_lo * f_mid <= 0.0 {
                hi = mid;
            } else {
                lo = mid;
                f_lo = f_mid;
            }
        }
        0.5 * (lo + hi)
    }

    /// Attic-air balance [W]: roof conduction gain minus ceiling conduction
    /// loss to the conditioned zone minus infiltration loss to outdoor air.
    fn attic_balance_w(&self, t_attic_c: f64) -> f64 {
        let mut roof_gain_w = 0.0;
        for &azimuth_deg in &self.roof_azimuths_deg {
            let t_skin_c = self.roof_skin_c(t_attic_c, azimuth_deg);
            roof_gain_w += ATTIC_ROOF_AREA_M2 * (t_skin_c - t_attic_c)
                / (self.r_mat_roof_m2_k_w + self.r_film_roof_int_m2_k_w);
        }
        let ceiling_loss_w = ATTIC_CEILING_AREA_M2 * (t_attic_c - ATTIC_TARGET_CONDITIONED_C)
            / (self.r_mat_ceiling_m2_k_w + 2.0 * self.r_film_ceiling_m2_k_w);
        let infiltration_loss_w = if self.use_ela_infiltration {
            let h_inf = self.rho_kg_m3 * self.infiltration_flow_m3_s(t_attic_c) * 1006.0;
            h_inf * (t_attic_c - ATTIC_OUTDOOR_C)
        } else {
            0.0
        };
        roof_gain_w - ceiling_loss_w - infiltration_loss_w
    }

    fn solve(&self) -> AtticAnalyticSolution {
        let mut lo = -30.0;
        let mut hi = 140.0;
        let mut g_lo = self.attic_balance_w(lo);
        let g_hi = self.attic_balance_w(hi);
        assert!(
            g_lo * g_hi < 0.0,
            "independent attic balance must bracket a root: g({lo})={g_lo}, g({hi})={g_hi}"
        );
        for _ in 0..128 {
            let mid = 0.5 * (lo + hi);
            let g_mid = self.attic_balance_w(mid);
            if g_lo * g_mid <= 0.0 {
                hi = mid;
            } else {
                lo = mid;
                g_lo = g_mid;
            }
        }
        let t_attic_c = 0.5 * (lo + hi);
        let t_skin_c = self
            .roof_azimuths_deg
            .iter()
            .map(|&azimuth_deg| self.roof_skin_c(t_attic_c, azimuth_deg))
            .collect();
        AtticAnalyticSolution {
            t_skin_c,
            t_attic_c,
        }
    }

    fn residual_w(&self, solution: &AtticAnalyticSolution) -> (Vec<f64>, f64) {
        let surface_residuals = self
            .roof_azimuths_deg
            .iter()
            .zip(solution.t_skin_c.iter())
            .map(|(&azimuth_deg, &t_skin_c)| {
                self.roof_balance_w(t_skin_c, solution.t_attic_c, azimuth_deg)
            })
            .collect();
        (surface_residuals, self.attic_balance_w(solution.t_attic_c))
    }
}

#[test]
fn attic_steady_state_matches_energyplus_surface_and_zone_balances() {
    let local_wind_factor =
        terrain_wind_speed_for_class(1.0, TerrainClass::Suburban, attic_roof_centroid_m());
    assert!(
        (local_wind_factor - 0.592_357_78).abs() < 1e-8,
        "suburban roof centroid wind factor must be 0.59235778, got {local_wind_factor}"
    );

    // Two-roof suburban steady state closes every independent surface and
    // attic-air balance at the analytical solution.
    let suburban_model =
        AtticBalanceModel::new(local_wind_factor, ATTIC_WIND_DIR_DEG, &[0.0, 180.0], true);
    let suburban_solution = suburban_model.solve();
    let (surface_residuals, attic_residual) = suburban_model.residual_w(&suburban_solution);
    for (idx, residual) in surface_residuals.iter().enumerate() {
        assert!(
            residual.is_finite() && residual.abs() <= 1e-8,
            "independent roof {idx} surface balance residual must close within 1e-8 W, got \
             {residual} W"
        );
    }
    assert!(
        attic_residual.is_finite() && attic_residual.abs() <= 1e-8,
        "independent attic-air balance residual must close within 1e-8 W, got {attic_residual} W"
    );

    let suburban = run_attic_steady_state(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        ATTIC_STEP_S,
        true,
    );
    assert!(
        (suburban.t_attic_c - suburban_solution.t_attic_c).abs() <= 0.15,
        "suburban attic steady state {} C must match the independent balance {} C within 0.15 K",
        suburban.t_attic_c,
        suburban_solution.t_attic_c
    );
    assert!(
        (suburban.t_conditioned_c - ATTIC_TARGET_CONDITIONED_C).abs() <= 0.05,
        "conditioned zone must hold its cooling setpoint {} C, got {} C",
        ATTIC_TARGET_CONDITIONED_C,
        suburban.t_conditioned_c
    );

    // The roof and ceiling assembly is timestep-invariant: the same physical
    // state at 3600 s and 600 s steps matches the independent balance.
    let dry_model =
        AtticBalanceModel::new(local_wind_factor, ATTIC_WIND_DIR_DEG, &[0.0, 180.0], false);
    let dry_solution = dry_model.solve();
    let dry_fine = run_attic_steady_state(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        600.0,
        false,
    );
    let dry_coarse = run_attic_steady_state(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        3600.0,
        false,
    );
    assert!(
        (dry_fine.t_attic_c - dry_solution.t_attic_c).abs() <= 0.15
            && (dry_coarse.t_attic_c - dry_solution.t_attic_c).abs() <= 0.15,
        "infiltration-free attic steady state must match the independent balance {} C at both \
         steps: 600 s {} C, 3600 s {} C",
        dry_solution.t_attic_c,
        dry_fine.t_attic_c,
        dry_coarse.t_attic_c
    );
    assert!(
        (dry_coarse.t_attic_c - dry_fine.t_attic_c).abs() <= 0.05,
        "the roof/ceiling/skin assembly must be timestep-invariant: 3600 s {} C vs 600 s {} C",
        dry_coarse.t_attic_c,
        dry_fine.t_attic_c
    );

    // Unadjusted meteorological wind gives a much cooler attic, proving the
    // terrain-corrected local wind factor reaches the live roof solve.
    let unadjusted_model = AtticBalanceModel::new(1.0, ATTIC_WIND_DIR_DEG, &[0.0, 180.0], true);
    let unadjusted_solution = unadjusted_model.solve();
    let unadjusted =
        run_attic_steady_state(ATTIC_WIND_DIR_DEG, 1.0, &[0.0, 180.0], ATTIC_STEP_S, true);
    assert!(
        (unadjusted.t_attic_c - unadjusted_solution.t_attic_c).abs() <= 0.15,
        "unadjusted-wind attic steady state {} C must match the independent balance {} C within \
         0.15 K",
        unadjusted.t_attic_c,
        unadjusted_solution.t_attic_c
    );
    assert!(
        suburban.t_attic_c - unadjusted.t_attic_c > 2.5,
        "terrain-adjusted suburban wind must warm the attic by more than 2.5 K over the \
         unadjusted met wind: suburban {} C, unadjusted {} C",
        suburban.t_attic_c,
        unadjusted.t_attic_c
    );

    // One pitched roof facing the wind versus backing to it proves the
    // windward/leeward MoWITT branch selection reaches the attic.
    let windward_model = AtticBalanceModel::new(local_wind_factor, 0.0, &[0.0], true);
    let leeward_model = AtticBalanceModel::new(local_wind_factor, 180.0, &[0.0], true);
    let windward_solution = windward_model.solve();
    let leeward_solution = leeward_model.solve();
    let windward = run_attic_steady_state(0.0, local_wind_factor, &[0.0], ATTIC_STEP_S, true);
    let leeward = run_attic_steady_state(180.0, local_wind_factor, &[0.0], ATTIC_STEP_S, true);
    assert!(
        (windward.t_attic_c - windward_solution.t_attic_c).abs() <= 0.15,
        "windward attic steady state {} C must match the independent balance {} C within 0.15 K",
        windward.t_attic_c,
        windward_solution.t_attic_c
    );
    assert!(
        (leeward.t_attic_c - leeward_solution.t_attic_c).abs() <= 0.15,
        "leeward attic steady state {} C must match the independent balance {} C within 0.15 K",
        leeward.t_attic_c,
        leeward_solution.t_attic_c
    );
    assert!(
        leeward.t_attic_c > windward.t_attic_c,
        "the leeward roof backs to the wind and must run warmer: leeward {} C, windward {} C",
        leeward.t_attic_c,
        windward.t_attic_c
    );
}

#[test]
fn attic_infiltration_balance_is_timestep_independent() {
    let local_wind_factor =
        terrain_wind_speed_for_class(1.0, TerrainClass::Suburban, attic_roof_centroid_m());
    let model = AtticBalanceModel::new(local_wind_factor, ATTIC_WIND_DIR_DEG, &[0.0, 180.0], true);
    let expected = model.solve().t_attic_c;
    let fine = run_attic_steady_state(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        600.0,
        true,
    );
    let coarse = run_attic_steady_state(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        3600.0,
        true,
    );

    let fine_error = (fine.t_attic_c - expected).abs();
    let coarse_error = (coarse.t_attic_c - expected).abs();
    let spread = (coarse.t_attic_c - fine.t_attic_c).abs();
    assert!(
        fine_error <= 0.15 && coarse_error <= 0.15 && spread <= 0.05,
        "infiltration-enabled attic balance must hold at supported timesteps: \
         independent {expected} C, 600 s {} C (error {fine_error} K), \
         3600 s {} C (error {coarse_error} K), spread {spread} K",
        fine.t_attic_c,
        coarse.t_attic_c
    );
}

#[test]
fn multi_zone_infiltration_balance_is_timestep_independent() {
    let local_wind_factor =
        terrain_wind_speed_for_class(1.0, TerrainClass::Suburban, attic_roof_centroid_m());
    let model = AtticBalanceModel::new(local_wind_factor, ATTIC_WIND_DIR_DEG, &[0.0, 180.0], true);
    let expected = model.solve().t_attic_c;
    let fine = run_attic_steady_state_with_conditioned_ach(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        600.0,
        true,
        0.5,
    );
    let coarse = run_attic_steady_state_with_conditioned_ach(
        ATTIC_WIND_DIR_DEG,
        local_wind_factor,
        &[0.0, 180.0],
        3600.0,
        true,
        0.5,
    );

    let fine_error = (fine.t_attic_c - expected).abs();
    let coarse_error = (coarse.t_attic_c - expected).abs();
    let spread = (coarse.t_attic_c - fine.t_attic_c).abs();
    assert!(
        fine_error <= 0.15 && coarse_error <= 0.15 && spread <= 0.05,
        "conditioned-zone and attic infiltration must compose at supported timesteps: \
         independent {expected} C, 600 s {} C (error {fine_error} K), \
         3600 s {} C (error {coarse_error} K), spread {spread} K",
        fine.t_attic_c,
        coarse.t_attic_c
    );
    assert!(
        (fine.t_conditioned_c - ATTIC_TARGET_CONDITIONED_C).abs() <= 0.05
            && (coarse.t_conditioned_c - ATTIC_TARGET_CONDITIONED_C).abs() <= 0.05,
        "the independent attic balance assumes the conditioned setpoint {} C: 600 s {} C, \
         3600 s {} C",
        ATTIC_TARGET_CONDITIONED_C,
        fine.t_conditioned_c,
        coarse.t_conditioned_c
    );
}

#[test]
fn doorway_mixing_cools_hot_zone_and_publishes_typed_exchange() {
    let env = two_zone_env(30.0, 20.0, 20.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: vec![DoorwayConfig::new(
            "living_door",
            ZONE1,
            ZONE2,
            0.9,
            2.1,
            DoorwayOpenFraction::Constant(1.0),
        )],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 30.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 30.0;
    snap.x[1] = 20.0;
    solver.restore_state(&snap).unwrap();
    let ports = two_zone_ports();
    let update = solver
        .resolve_new(&ports, &env, Duration::from_secs(60))
        .unwrap();
    assert_eq!(update.interzone_exchanges.len(), 1);
    let exchange = &update.interzone_exchanges[0];
    assert_eq!(exchange.connection_id, "living_door");
    assert_eq!(exchange.from_zone, ZONE1);
    assert_eq!(exchange.to_zone, ZONE2);
    assert!(exchange.open_fraction == 1.0);
    assert!(
        exchange.volume_flow_m3_s > 0.1,
        "flow={}",
        exchange.volume_flow_m3_s
    );
    assert!(exchange.mass_flow_kg_s > 0.0);
    assert!(
        exchange.sensible_w > 0.0,
        "sensible={}",
        exchange.sensible_w
    );
    assert!(exchange.moisture_mass_flow_kg_s.is_none());
    let t1 = update
        .zone_temperatures_c
        .iter()
        .find(|(z, _)| *z == ZONE1)
        .unwrap()
        .1;
    let t2 = update
        .zone_temperatures_c
        .iter()
        .find(|(z, _)| *z == ZONE2)
        .unwrap()
        .1;
    assert!(t1 < 30.0 && t2 > 20.0, "t1={t1}, t2={t2}");
    assert!(t1 > t2, "mixing should not overshoot: t1={t1}, t2={t2}");
    let (gains, stored, loss) = solver.thermal_balance_terms();
    let residual = gains.iter().sum::<f64>() - stored - loss;
    assert!(residual.abs() < 1e-8, "balance residual {residual}");
    assert!(!solver.last_mixing().is_empty());
}

#[test]
fn simultaneous_ideal_targets_hit_distinct_coupled_zone_targets() {
    let env = two_zone_env(20.0, 26.0, 20.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        doorways: vec![DoorwayConfig::new(
            "living_door",
            ZONE1,
            ZONE2,
            0.9,
            2.1,
            DoorwayOpenFraction::Constant(1.0),
        )],
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let mut snap = solver.snapshot_state();
    snap.x[0] = 20.0;
    snap.x[1] = 26.0;
    solver.restore_state(&snap).unwrap();
    let ports = two_zone_ports();
    solver.prepare_inputs(&ports, &env).unwrap();
    let requests = [
        IdealCapacityRequest::fixed(ZONE1, 22.0),
        IdealCapacityRequest::fixed(ZONE2, 24.0),
    ];
    let mut capacities = Vec::new();
    solver
        .solve_ideal_capacities_for_targets(&requests, &mut capacities)
        .unwrap();
    assert_eq!(capacities.len(), 2);
    let q1 = capacities.iter().find(|(z, _)| *z == ZONE1).unwrap().1;
    let q2 = capacities.iter().find(|(z, _)| *z == ZONE2).unwrap().1;
    let mut delivery = two_zone_ports();
    for (acc, q) in delivery.thermal.iter_mut().zip([q1, q2]) {
        if q >= 0.0 {
            acc.add(q, 0.0, 0.0, ThermalCategory::HvacHeating);
        } else {
            acc.add(q, 0.0, 0.0, ThermalCategory::HvacCooling);
        }
    }
    let update = solver
        .resolve_new(&delivery, &env, Duration::from_secs(60))
        .unwrap();
    let t1 = update
        .zone_temperatures_c
        .iter()
        .find(|(z, _)| *z == ZONE1)
        .unwrap()
        .1;
    let t2 = update
        .zone_temperatures_c
        .iter()
        .find(|(z, _)| *z == ZONE2)
        .unwrap()
        .1;
    assert!((t1 - 22.0).abs() < 1e-9, "t1={t1}, q1={q1}");
    assert!((t2 - 24.0).abs() < 1e-9, "t2={t2}, q2={q2}");
}

/// Preparing a ventilation roster validates and stages its replacement
/// buffers without mutating the solver; committing it installs those buffers
/// with zero allocations, and an invalid update is rejected with the solver
/// unchanged.
#[test]
fn prepared_ventilation_roster_rejects_invalid_update_and_commits_without_allocating() {
    use std::collections::BTreeMap;

    use hares_physics::duct_model::MechanicalVentilationDirection;

    let env = two_zone_env(20.0, 26.0, 10.0);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE1,
        ..ThermalSolverConfig::new(ZONE1)
    };
    let mut solver = build_two_zone_solver(&env, 20.0, config);
    let before = solver.snapshot_state();

    let invalid = VentilationRosterUpdate {
        balanced: true,
        direction: MechanicalVentilationDirection::Balanced,
        sensible_recovery_efficiency: 1.5,
        latent_recovery_efficiency: 0.0,
        primary_flow_m3_s: 0.05,
        zone_flows_m3_s: BTreeMap::new(),
    };
    solver
        .prepare_ventilation_roster(&invalid)
        .expect_err("an out-of-range recovery efficiency must fail preparation");
    assert_eq!(
        solver.snapshot_state(),
        before,
        "a rejected ventilation roster preparation must leave the solver unchanged"
    );

    let update = VentilationRosterUpdate {
        balanced: true,
        direction: MechanicalVentilationDirection::Balanced,
        sensible_recovery_efficiency: 0.55,
        latent_recovery_efficiency: 0.2,
        primary_flow_m3_s: 0.06,
        zone_flows_m3_s: BTreeMap::from([(ZONE2, 0.02)]),
    };
    let prepared = solver
        .prepare_ventilation_roster(&update)
        .expect("a valid roster prepares");
    assert_eq!(
        solver.snapshot_state(),
        before,
        "preparing a ventilation roster must not mutate the solver"
    );
    let before_commit = thread_allocations().expect("the test installs the counting allocator");
    solver.commit_ventilation_roster(prepared);
    let after_commit = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after_commit - before_commit,
        0,
        "commit_ventilation_roster allocated {} times",
        after_commit - before_commit
    );
    assert_eq!(solver.config().ventilation.balanced, update.balanced);
    assert_eq!(
        solver.config().ventilation.sensible_recovery_efficiency,
        update.sensible_recovery_efficiency
    );
    assert_eq!(
        solver.config().ventilation_flow_m3_s,
        update.primary_flow_m3_s
    );
    assert_eq!(
        solver.config().ventilation.zone_flow_m3_s.get(&ZONE2),
        Some(&0.02)
    );
}

#[path = "multi_zone_coupling/doorway.rs"]
mod doorway;
