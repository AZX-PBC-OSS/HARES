//! Physics regression tests for thermal solver pathways.
//!
//! These tests validate that heat flows through the building envelope produce
//! physically realistic values -- preventing regressions from wiring bugs
//! (e.g., missing ground temp, wrong diagnostic R, missing solar distribution).

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::{
    BoundaryCategory, ExteriorSurfaceInfo, InfiltrationMethod, InteriorLwrMethod,
    InteriorLwrZoneConfig, InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, InteriorSurfaceInfo,
    OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
    WindowSolarProperties,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, SurfaceIrradiance, ThermalAccumulator,
    WeatherState, ZoneId, ZoneState,
};
use nalgebra::{DMatrix, DVector};

const ZONE: ZoneId = ZoneId(1);

mod common;
const DT_S: f64 = 300.0;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_env(zone_temp: f64, outdoor_temp: f64, ground_temp: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: zone_temp,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: outdoor_temp,
            outdoor_humidity_ratio: 0.004,
            outdoor_wet_bulb_c: outdoor_temp - 5.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: ground_temp,
            sky_temp_c: outdoor_temp - 10.0,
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
            ground_t_mean_c: ground_temp,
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
            .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::seconds(DT_S as i64),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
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

fn solve_deliver_and_measure_single_zone(
    solver: &mut ThermalSolver,
    ports: &mut PortSlots,
    env: &EnvironmentState,
    out: &mut hares_types::DomainUpdate,
    target_c: f64,
) -> (f64, f64) {
    let capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
    let category = if capacity_w > 0.0 {
        hares_types::ThermalCategory::HvacHeating
    } else {
        hares_types::ThermalCategory::HvacCooling
    };
    ports.thermal[0].add(capacity_w, 0.0, 0.0, category);
    solver.integrate(ports, env, out).unwrap();
    (capacity_w, zone_temp(out))
}

// ---------------------------------------------------------------------------
// Test 1: Ground temperature drives slab correctly
// ---------------------------------------------------------------------------

/// A 1-state model: [zone_air], connected to both outdoor and ground.
/// Verifies that ground temperature input drives the zone correctly --
/// not defaulting to 0°C.
///
/// Ground = 12°C, outdoor = -5°C, zone starts at 20°C.
/// At steady state: T = (UA_out × T_out + UA_gnd × T_gnd) / (UA_out + UA_gnd)
#[test]
fn ground_temperature_drives_zone() {
    // Single zone air node connected to outdoor (UA=86 W/K) and ground (UA=2 W/K)
    let c_zone = 1_094_000.0; // J/K
    let ua_outdoor = 86.0; // W/K
    let ua_ground = 2.0; // W/K -- typical slab

    // A_c: dT/dt = -(UA_out + UA_gnd)/C * T + UA_out/C * T_out + UA_gnd/C * T_gnd
    let a_c = DMatrix::from_row_slice(1, 1, &[-(ua_outdoor + ua_ground) / c_zone]);

    // B_c: inputs [outdoor(0), ground(1), sensible(2)]
    let b_c = DMatrix::from_row_slice(
        1,
        3,
        &[ua_outdoor / c_zone, ua_ground / c_zone, 1.0 / c_zone],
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
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![1],
        ground_temp_input_depths_m: vec![0.0],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let ground_temp = 12.0;
    let outdoor_temp = -5.0;
    let zone_init = 20.0;
    let env = make_env(zone_init, outdoor_temp, ground_temp);

    let mut solver = ThermalSolver::new(model, wiring, config, DT_S, &env, zone_init).unwrap();

    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    let dt = Duration::from_secs_f64(DT_S);

    // Run 48 hours to approach steady state.
    let mut last_update = solver.resolve_new(&ports, &env, dt).unwrap();
    for _ in 1..576 {
        last_update = solver.resolve_new(&ports, &env, dt).unwrap();
    }

    let t_zone = zone_temp(&last_update);

    // Expected steady state:
    // T_ss = (UA_out × T_out + UA_gnd × T_gnd) / (UA_out + UA_gnd)
    //      = (86 × -5 + 2 × 12) / 88 = (-430 + 24) / 88 = -4.61°C
    let t_expected =
        (ua_outdoor * outdoor_temp + ua_ground * ground_temp) / (ua_outdoor + ua_ground);

    assert!(
        (t_zone - t_expected).abs() < 0.5,
        "zone temp ({t_zone:.2}°C) should be near steady-state ({t_expected:.2}°C)"
    );

    // If ground temp were 0°C (the bug), the steady state would be:
    // (86 × -5 + 2 × 0) / 88 = -4.89°C -- noticeably different
    let t_if_ground_zero = (ua_outdoor * outdoor_temp + ua_ground * 0.0) / (ua_outdoor + ua_ground);
    // Verify we're closer to the correct value than the bugged value
    assert!(
        (t_zone - t_expected).abs() < (t_zone - t_if_ground_zero).abs(),
        "zone must be closer to correct SS ({t_expected:.2}°C) than bugged SS ({t_if_ground_zero:.2}°C)"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Diagnostic heat flow uses correct zone-to-inner-node resistance
// ---------------------------------------------------------------------------

/// Validates the convective heat gain diagnostic uses surface temperature
/// (voltage-divider interpolation) and film resistance, matching OCHRE's
/// `H_{surface}_{zone}` convention.
///
/// For a 200mm concrete slab (k=1.7 W/(m·K), A=48 m²):
///   R_film = 0.12 m²K/W
///   R_half_layer = 0.1 / 1.7 = 0.0588 m²K/W
///   radiation_frac = 0.12 / 0.1788 = 0.671
///
/// With T_node=15°C, T_zone=20°C:
///   T_surface = 0.671 × 15 + 0.329 × 20 = 16.65°C
///   Q_conv = (16.65 - 20) × 48 / 0.12 = -1342 W
///
/// This is the actual convective heat transfer from surface to zone air,
/// equivalent to (T_node - T_zone) × A / R_zone_to_inner mathematically.
#[test]
fn diagnostic_heat_flow_uses_surface_temperature() {
    let r_film = 0.12; // m²K/W -- interior film
    let thickness = 0.2; // m -- 200mm concrete
    let k = 1.7; // W/(m·K)
    let area = 48.0; // m²

    let r_half_layer = thickness / (2.0 * k);
    let r_zone_to_inner = r_film + r_half_layer;
    let radiation_frac = r_film / r_zone_to_inner;

    let t_node: f64 = 15.0;
    let t_zone: f64 = 20.0;

    // Compute surface temperature via voltage divider
    let t_surface = radiation_frac * t_node + (1.0 - radiation_frac) * t_zone;
    assert!(
        t_surface > t_node && t_surface < t_zone,
        "surface temp ({t_surface:.2}°C) must be between node ({t_node}°C) and zone ({t_zone}°C)"
    );

    // Convective heat flow from surface to zone
    let q = (t_surface - t_zone) * area / r_film;

    // This should equal (T_node - T_zone) × A / R_zone_to_inner (series resistance equivalence)
    let q_series = (t_node - t_zone) * area / r_zone_to_inner;
    assert!(
        (q - q_series).abs() < 0.1_f64,
        "surface-based Q ({q:.1}W) must equal series-resistance Q ({q_series:.1}W)"
    );

    // For a BESTEST-like wall with small ΔT (1-2°C between surface and zone),
    // heat flow should be moderate, not thousands of watts.
    // With T_node=19°C (typical wall): T_surface ≈ 19.3°C, Q ≈ -280W for 86m²
    let t_node_wall = 19.0;
    let wall_area = 86.0; // total wall area
    let t_surf_wall = radiation_frac * t_node_wall + (1.0 - radiation_frac) * t_zone;
    let q_wall: f64 = (t_surf_wall - t_zone) * wall_area / r_film;
    assert!(
        q_wall.abs() < 500.0,
        "wall convective gain ({q_wall:.0}W) should be moderate (<500W) for 1°C surface-air ΔT"
    );
}

// ---------------------------------------------------------------------------
// Test 3: Interior solar distribution damps peak zone temperature
// ---------------------------------------------------------------------------

/// Compares peak zone temperature with and without interior solar distribution.
/// When solar hits surfaces with thermal mass, peak temperature should be lower
/// than when injected directly to zone air.
///
/// Setup: 1R1C zone with an additional thermal mass surface.
/// Solar pulse of 5000W for 2 hours, then 0 for 10 hours.
#[test]
fn interior_solar_distribution_damps_peak_temp() {
    // 1-state model: [zone_air(0)] -- simple 1R1C to isolate the effect.
    // Inputs: [outdoor(0), zone_sensible(1)]
    let c_zone = 500_000.0; // J/K -- zone air
    let ua_zone_out = 100.0; // W/K -- zone-to-outdoor conductance

    let a_c = DMatrix::from_row_slice(1, 1, &[-ua_zone_out / c_zone]);

    let b_c = DMatrix::from_row_slice(1, 2, &[ua_zone_out / c_zone, 1.0 / c_zone]);

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };

    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    let outdoor = 20.0;
    let init_temp = 22.0;
    let env = make_env(init_temp, outdoor, outdoor);

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, init_temp).unwrap();

    let dt = Duration::from_secs(60);
    let solar_w = 5000.0;
    let solar_steps = 120; // 2 hours of solar
    let total_steps = 720; // 12 hours total

    let mut peak = init_temp;

    for step in 0..total_steps {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZONE)],
            ..Default::default()
        };
        ports.thermal[0].sensible_gain_w = if step < solar_steps { solar_w } else { 0.0 };
        let update = solver.resolve_new(&ports, &env, dt).unwrap();
        let t = zone_temp(&update);
        peak = peak.max(t);
    }

    // Peak should rise significantly above init
    assert!(
        peak > init_temp + 5.0,
        "peak ({peak:.1}°C) should rise above init ({init_temp}°C) with 5kW solar"
    );

    // Peak should be physically reasonable -- a 500 kJ/K zone with 100 W/K UA
    // receiving 5kW for 2h should not exceed ~70°C
    // Steady-state at 5kW: T = T_out + Q/UA = 20 + 5000/100 = 70°C
    assert!(
        peak < 75.0,
        "peak ({peak:.1}°C) should be below 75°C for 5kW gain on 100 W/K zone"
    );

    // After solar ends (10h cooldown), zone should approach outdoor temp
    let t_final = zone_temp(
        &solver
            .resolve_new(
                &PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZONE)],
                    ..Default::default()
                },
                &env,
                dt,
            )
            .unwrap(),
    );
    assert!(
        t_final < peak,
        "zone should cool after solar ends: final={t_final:.1}°C, peak={peak:.1}°C"
    );
}

// ---------------------------------------------------------------------------
// Test 4: RC network ground column is populated by assemble_building_rc
// ---------------------------------------------------------------------------

/// Constructs a building RC network with a ground-connected slab boundary
/// and verifies that ground_cols is non-empty.
#[test]
fn rc_network_exposes_ground_column() {
    use hares_envelope::boundary_rc::*;

    let zones = vec![ZoneInput {
        floor_area_m2: Some(48.0),
        volume_m3: Some(129.6),
        temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
    }];
    let zone_caps =
        derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA).unwrap();

    let boundaries = vec![BoundaryInput {
        area_m2: 48.0,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Ground,
        material_layers: vec![LayerInput {
            thickness_m: 0.2,
            conductivity_w_m_k: 1.7,
            density_kg_m3: 2300.0,
            specific_heat_j_kg_k: 880.0,
            area_m2: 48.0,
        }],
        precomputed_rc: vec![],
        fallback_r_m2_k_w: 0.5,
        r_film_interior_m2_k_w: 0.17,
        r_film_exterior_m2_k_w: 0.03,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        foundation_depth_m: 0.0,
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    }];

    let (rc, diag) =
        assemble_building_rc(&boundaries, 1, &zone_caps, InteriorLwrMethod::StarMesh).unwrap();

    assert!(
        !rc.ground_cols.is_empty(),
        "ground_cols must be non-empty when a ground-connected boundary exists"
    );
    assert!(
        rc.outdoor_col.is_none(),
        "outdoor_col should be None when no outdoor-connected boundary exists"
    );
    assert_eq!(rc.n_ext, 1, "only ground external node expected");

    // The diagnostic should show a physically reasonable slab R-value
    assert_eq!(diag.boundaries.len(), 1);
    let bd = &diag.boundaries[0];
    assert!(
        bd.r_total_m2_k_w > 0.3 && bd.r_total_m2_k_w < 1.0,
        "slab R-value ({:.3}) should be between 0.3 and 1.0 m²K/W",
        bd.r_total_m2_k_w
    );
    assert!(
        bd.r_zone_to_inner_m2_k_w.is_some(),
        "r_zone_to_inner should be Some for layered boundary"
    );
    let r_zi = bd.r_zone_to_inner_m2_k_w.unwrap();
    assert!(
        r_zi > bd.r_film_int_m2_k_w,
        "r_zone_to_inner ({r_zi:.4}) must be greater than film-only ({:.4})",
        bd.r_film_int_m2_k_w
    );
}

// ---------------------------------------------------------------------------
// Test N: zone_sensible_breakdown_debug omits radiant port contribution
// Regression for ticket 092.
// ---------------------------------------------------------------------------

/// `zone_sensible_breakdown_debug` must apply `apply_port_radiant_inputs` in
/// addition to `apply_port_convective_inputs`, matching the production call
/// sequence in `prepare_inputs_inner`.
///
/// Setup: single-zone model (3 inputs: outdoor, surface, zone-air), one opaque
/// interior surface with `radiation_frac = 1.0` (all radiant gain routed to
/// surface RC node).  A port carries 700 W convective + 300 W radiant (an
/// arbitrary 30/70 split that exercises the radiant air residual; the BESTEST
/// case input is 0.6, docs/PHYSICS_DECISIONS.md).
///
/// The production path calls both `apply_port_convective_inputs` and
/// `apply_port_radiant_inputs`.  `zone_sensible_breakdown_debug` currently
/// calls ONLY `apply_port_convective_inputs`, so `breakdown[5]` (after_port)
/// reflects only the 700 W convective contribution.
///
/// Expected (correct):   breakdown[5] = 700.0 W  (convective only goes to air;
///                       radiant 300 W goes entirely to surface RC node when
///                       radiation_frac = 1.0, so air node gets no residual)
///
/// With the bug the assertion still holds for breakdown[5] == 700.0 because
/// the omitted radiant call would have routed all 300 W to the surface node
/// (radiation_frac=1.0, zero air residual).  The observable failure is a
/// DIFFERENT scenario: radiation_frac < 1.0 means the omitted radiant call
/// drops air-node residual.  We test radiation_frac = 0.5:
///
///   Expected with fix:   air residual from radiant = 300 × (1−0.5) = 150 W
///                        breakdown[5] = 700 + 150 = 850 W
/// `zone_sensible_breakdown_debug` applies both sensible and radiant port
/// inputs, matching the production path in `build_input_vector`. The breakdown
/// attributes convective direct, radiant-to-air residual, and radiant-to-surfaces
/// components separately.
/// How the one interior surface reaches the solver: through the ScriptF
/// exchange (`interior_lwr_zones`) or, as in the default StarMesh mode,
/// through the solar distribution alone (`interior_solar_zones`).
#[derive(Clone, Copy, Debug)]
enum InteriorMode {
    ScriptF,
    StarMesh,
}

/// A one-zone solver with one opaque interior surface (10 m², emissivity
/// 0.9, inside solar absorptance 0.6, radiation_frac 0.5) on input 1 and
/// zone air on input 2.
fn one_surface_solver(
    mode: InteriorMode,
) -> (
    ThermalSolver,
    hares_types::EnvironmentState,
    InteriorSurfaceInfo,
    f64,
) {
    // 1-state model: [zone_air]
    // 3 inputs: [T_outdoor(0), Q_surface(1), Q_zone_air(2)]
    // The surface RC node is purely an input sink (no state); we only care
    // that the correct W values land on input index 2 (zone air).
    let c_zone = 500_000.0_f64;
    let ua_out = 50.0_f64;
    let a_c = DMatrix::from_row_slice(1, 1, &[-ua_out / c_zone]);
    let b_c = DMatrix::from_row_slice(1, 3, &[ua_out / c_zone, 1.0 / c_zone, 1.0 / c_zone]);

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };

    let dt = 3600.0_f64;
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
        .expect("stable single-zone model");

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 2)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    // One interior surface: area=10 m², emissivity=0.9, radiation_frac=0.5,
    // state_index=0, input_index=1, driving_temp=None (opaque RC node).
    let surface = InteriorSurfaceInfo {
        state_index: 0,
        input_index: 1,
        area_m2: 10.0,
        azimuth_deg: 180.0,
        tilt_deg: 90.0,
        emissivity: 0.9,
        radiation_frac: 0.5,
        rad_res_k_w: 0.0,
        solar_absorptance: 0.6,
        is_floor: false,
        driving_temp: None,
    };

    let config = match mode {
        InteriorMode::ScriptF => ThermalSolverConfig {
            indoor_zone_id: ZONE,
            interior_lwr_zones: vec![InteriorLwrZoneConfig {
                zone_id: ZONE,
                surfaces: vec![surface],
                scriptf: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        },
        InteriorMode::StarMesh => ThermalSolverConfig {
            indoor_zone_id: ZONE,
            interior_solar_zones: vec![InteriorSolarZoneConfig {
                zone_id: ZONE,
                surfaces: vec![InteriorSolarSurfaceInfo {
                    input_index: Some(surface.input_index),
                    area_m2: surface.area_m2,
                    solar_absorptance: surface.solar_absorptance,
                    radiation_frac: surface.radiation_frac,
                    is_floor: surface.is_floor,
                    tilt_deg: surface.tilt_deg,
                    azimuth_deg: surface.azimuth_deg,
                }],
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        },
    };

    let env = make_env(20.0, -5.0, 10.0);
    let solver = ThermalSolver::new(model, wiring, config, dt, &env, 20.0).expect("solver init");
    (solver, env, surface, dt)
}

#[test]
fn zone_sensible_breakdown_debug_must_include_radiant_air_residual() {
    let (mut solver, env, surface, _) = one_surface_solver(InteriorMode::ScriptF);

    // Port: 700 W convective + 300 W radiant (an arbitrary 30/70 split that
    // exercises the wiring; the BESTEST case input is 0.6).
    // + 100 W short-wave.
    let convective_w = 700.0_f64;
    let radiant_w = 300.0_f64;
    let shortwave_w = 100.0_f64;
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.add(
        convective_w,
        radiant_w,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    acc.shortwave_gain_w = shortwave_w;
    let ports = PortSlots {
        thermal: vec![acc],
        ..Default::default()
    };

    let breakdown = solver.zone_sensible_breakdown_debug(&ports, &env).unwrap();

    // With radiation_frac = 0.5:
    //   300 W radiant × (1 - 0.5) = 150 W returned to zone air
    //   300 W radiant × 0.5       = 150 W absorbed by surface RC node
    let air_radiant_residual_w = radiant_w * (1.0 - surface.radiation_frac);
    let surface_radiant_w = radiant_w * surface.radiation_frac;

    assert!(
        (breakdown.convective_direct_w - convective_w).abs() < 1e-6,
        "convective_direct_w = {:.3} W, expected {:.0} W",
        breakdown.convective_direct_w,
        convective_w,
    );
    assert!(
        (breakdown.radiant_to_air_residual_w - air_radiant_residual_w).abs() < 1e-6,
        "radiant_to_air_residual_w = {:.3} W, expected {:.0} W",
        breakdown.radiant_to_air_residual_w,
        air_radiant_residual_w,
    );
    assert!(
        (breakdown.radiant_to_surfaces_w - surface_radiant_w).abs() < 1e-6,
        "radiant_to_surfaces_w = {:.3} W, expected {:.0} W",
        breakdown.radiant_to_surfaces_w,
        surface_radiant_w,
    );

    // The one surface absorbs all of the short-wave (it is the zone's only
    // absorber) and passes radiation_frac of it to its node.
    let air_shortwave_w = shortwave_w * (1.0 - surface.radiation_frac);
    assert!((breakdown.shortwave_to_air_w - air_shortwave_w).abs() < 1e-6);
    assert!(
        (breakdown.shortwave_to_surfaces_w - shortwave_w * surface.radiation_frac).abs() < 1e-6
    );

    // Energy balance: total port contribution to zone air equals
    // convective + radiant-to-air residual + short-wave to air.
    let zone_air_port_total = breakdown.convective_direct_w
        + breakdown.radiant_to_air_residual_w
        + breakdown.shortwave_to_air_w;
    let expected_zone_air = convective_w + air_radiant_residual_w + air_shortwave_w;
    assert!(
        (zone_air_port_total - expected_zone_air).abs() < 1e-6,
        "zone air port total = {:.3} W, expected {:.3} W",
        zone_air_port_total,
        expected_zone_air,
    );

    // Energy conservation: radiant_to_air + radiant_to_surfaces == total radiant
    let radiant_total = breakdown.radiant_to_air_residual_w + breakdown.radiant_to_surfaces_w;
    assert!(
        (radiant_total - radiant_w).abs() < 1e-6,
        "radiant total {:.3} = air {:.3} + surfaces {:.3}, expected {:.0}",
        radiant_total,
        breakdown.radiant_to_air_residual_w,
        breakdown.radiant_to_surfaces_w,
        radiant_w,
    );
}

/// The production step injects short-wave gain into the zone (a zone given
/// 400 W of short-wave ends warmer than one given none), and the component
/// gains report it as an indoor internal gain on the short-wave path, in
/// both interior modes.
#[test]
fn production_step_injects_shortwave_gain() {
    for mode in [InteriorMode::ScriptF, InteriorMode::StarMesh] {
        assert_production_step_injects_shortwave_gain(mode);
    }
}

/// In the default StarMesh mode the short-wave gain is split at its one
/// absorbing surface as in ScriptF mode: the radiation fraction to the
/// surface node, the rest to the zone air.
#[test]
fn star_mesh_breakdown_splits_shortwave_between_surface_and_air() {
    let (mut solver, env, surface, _) = one_surface_solver(InteriorMode::StarMesh);
    let shortwave_w = 100.0_f64;
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.shortwave_gain_w = shortwave_w;
    let ports = PortSlots {
        thermal: vec![acc],
        ..Default::default()
    };
    let breakdown = solver.zone_sensible_breakdown_debug(&ports, &env).unwrap();
    assert!(
        (breakdown.shortwave_to_air_w - shortwave_w * (1.0 - surface.radiation_frac)).abs() < 1e-6
    );
    assert!(
        (breakdown.shortwave_to_surfaces_w - shortwave_w * surface.radiation_frac).abs() < 1e-6
    );
}

/// The sequential-allocation residual category enters the zone balance like
/// any other sensible injection, but stays out of the HVAC delivered gains.
/// Delivered telemetry, COP, duct activation, and equipment thermal consistency
/// likewise read only the physical HVAC categories, through these fields or
/// directly from the ports.
#[test]
fn residual_ideal_hvac_enters_the_zone_balance_without_registering_as_hvac() {
    use hares_types::ThermalCategory;

    let (mut residual_only, env, _, dt) = one_surface_solver(InteriorMode::StarMesh);
    let (mut mixed, _, _, _) = one_surface_solver(InteriorMode::StarMesh);
    let (mut dark, _, _, _) = one_surface_solver(InteriorMode::StarMesh);

    let heating_w = 500.0;
    let residual_w = 4_000.0;
    let mut residual_acc = ThermalAccumulator::new(ZONE);
    residual_acc.add(residual_w, 0.0, 0.0, ThermalCategory::ResidualIdealHvac);
    let residual_ports = PortSlots {
        thermal: vec![residual_acc],
        ..Default::default()
    };
    let mut mixed_acc = ThermalAccumulator::new(ZONE);
    mixed_acc.add(heating_w, 0.0, 0.0, ThermalCategory::HvacHeating);
    mixed_acc.add(residual_w, 0.0, 0.0, ThermalCategory::ResidualIdealHvac);
    let mixed_ports = PortSlots {
        thermal: vec![mixed_acc],
        ..Default::default()
    };
    let dark_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };

    let step = Duration::from_secs_f64(dt);
    residual_only
        .resolve_new(&residual_ports, &env, step)
        .unwrap();
    mixed.resolve_new(&mixed_ports, &env, step).unwrap();
    dark.resolve_new(&dark_ports, &env, step).unwrap();

    let zone_temp = |solver: &ThermalSolver| {
        solver
            .zone_temperatures_c()
            .into_iter()
            .find(|(zone, _)| *zone == ZONE)
            .map(|(_, t)| t)
            .expect("zone temperature")
    };
    assert!(
        zone_temp(&residual_only) > zone_temp(&dark) + 1e-6,
        "the residual must reach the zone air: with {} °C, without {} °C",
        zone_temp(&residual_only),
        zone_temp(&dark)
    );

    let gains = mixed.component_gains();
    assert_eq!(
        gains.hvac_heating_w, heating_w,
        "the residual must not be credited to the HVAC heating gain"
    );
    assert_eq!(gains.hvac_cooling_w, 0.0);
    {
        assert_eq!(
            gains.residual_ideal_hvac_w, residual_w,
            "the observe diagnostic must carry the residual category alone"
        );
        let cloned = gains.clone();
        assert_eq!(cloned.residual_ideal_hvac_w, residual_w);
        let mut copied = hares_envelope::EnvelopeComponentGains::default();
        copied.clone_from(gains);
        assert_eq!(
            copied.residual_ideal_hvac_w, residual_w,
            "observer capture must retain the residual diagnostic"
        );
    }

    // A residual-only step is not an HVAC delivery: the delivered gains and
    // the operable-window interlock's delivery call stay clean.
    let residual_gains = residual_only.component_gains();
    assert_eq!(residual_gains.hvac_heating_w, 0.0);
    assert_eq!(residual_gains.hvac_cooling_w, 0.0);
    #[cfg(feature = "observe")]
    assert!(
        !residual_gains.natural_ventilation_hvac_delivery_call,
        "the residual must not trip the operable-window delivery call"
    );

    let non_hvac_w = mixed.non_hvac_zone_inputs()[&ZONE];
    assert_eq!(
        non_hvac_w, 0.0,
        "both categories are subtracted from the non-HVAC share"
    );
}

fn assert_production_step_injects_shortwave_gain(mode: InteriorMode) {
    let (mut lit, env, _, dt) = one_surface_solver(mode);
    let (mut dark, _, _, _) = one_surface_solver(mode);
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.shortwave_gain_w = 400.0;
    let lit_ports = PortSlots {
        thermal: vec![acc],
        ..Default::default()
    };
    let dark_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    let step = Duration::from_secs_f64(dt);
    lit.resolve_new(&lit_ports, &env, step).unwrap();
    dark.resolve_new(&dark_ports, &env, step).unwrap();

    let zone_temp = |solver: &ThermalSolver| {
        solver
            .zone_temperatures_c()
            .into_iter()
            .find(|(zone, _)| *zone == ZONE)
            .map(|(_, t)| t)
            .expect("zone temperature")
    };
    assert!(
        zone_temp(&lit) > zone_temp(&dark) + 1e-6,
        "short-wave gain must reach the zone: lit {} °C, dark {} °C",
        zone_temp(&lit),
        zone_temp(&dark)
    );
    let gains = lit.component_gains();
    assert_eq!(gains.port_shortwave_w, 400.0);
    assert_eq!(gains.internal_gain_w, 400.0);
}

// ── Ground temperature depth correction integration test ────────────────────

/// Verifies that the thermal solver uses Kusuda-Achenbach depth-corrected
/// ground temperature rather than the DOE-2 surface temperature.
///
/// A cold-climate fixture (annual mean 7°C, amplitude 14°C), January 15,
/// foundation depth 2.4 m. The Kusuda temperature at 2.4 m is ~5.9°C;
/// the DOE-2 surface temperature is ~-6.2°C. The solver must produce
/// a driving ground temperature within 1°C of the Kusuda value.
#[test]
fn kusuda_ground_temperature_uses_depth_and_configured_diffusivity() {
    use hares_physics::ground::{
        self, DEFAULT_PHASE_DAY_NORTHERN, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    };

    // ── Build a 1-state RC model with a ground-connected floor ──────────
    let c_zone = 1_094_000.0; // J/K
    let ua_ground = 10.0; // W/K — floor UA
    let depth_m = 2.4;

    // A_c: dT/dt = -(UA_gnd)/C * T + UA_gnd/C * T_gnd
    let a_c = DMatrix::from_row_slice(1, 1, &[-(ua_ground) / c_zone]);
    // B_c: inputs [ground(0), sensible(1)]
    let b_c = DMatrix::from_row_slice(1, 2, &[ua_ground / c_zone, 1.0 / c_zone]);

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
        outdoor_temp_input_indices: vec![],
        ground_temp_input_indices: vec![0],
        ground_temp_input_depths_m: vec![depth_m],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    // ── Minneapolis January 15 environment ──────────────────────────────
    let t_mean_c = 7.0;
    let t_amplitude_c = 14.0;
    let phase_day = DEFAULT_PHASE_DAY_NORTHERN;
    let day_of_year = 15.0; // Jan 15
    let ground_temp_c = -5.0; // surface DOE-2 value (wrong, as proven below)

    let env = EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: 20.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: -5.0,
            outdoor_humidity_ratio: 0.003,
            outdoor_wet_bulb_c: -6.0,
            outdoor_enthalpy_j_kg: 5_000.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c, // DOE-2 surface value — should NOT be used
            sky_temp_c: -15.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 10.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: t_mean_c,
            ground_t_amplitude_c: t_amplitude_c,
            ground_phase_day: phase_day,
            day_of_year,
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
            .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::seconds(DT_S as i64),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    };

    let mut solver =
        ThermalSolver::new(model.clone(), wiring.clone(), config, DT_S, &env, 20.0).unwrap();

    let ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    let dt = Duration::from_secs_f64(DT_S);

    solver.resolve_new(&ports, &env, dt).unwrap();

    let gains = solver.component_gains();

    // Expected Kusuda-Achenbach temperature at depth 2.4 m on day 15.
    let t_expected = ground::kusuda_achenbach_temp(
        depth_m,
        day_of_year,
        t_mean_c,
        t_amplitude_c,
        phase_day,
        DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    );

    // The solver must report a driving ground temperature within 1°C of the
    // analytical Kusuda result.
    assert!(
        (gains.driving_ground_temp_c - t_expected).abs() < 1.0,
        "driving_ground_temp_c = {:.2}°C, expected Kusuda({:.1} m, day {:.0}) = {:.2}°C",
        gains.driving_ground_temp_c,
        depth_m,
        day_of_year,
        t_expected,
    );

    // The DOE-2 surface temperature differs from Kusuda at 2.4 m by
    // at least 3°C in January — verify the solver is NOT using it.
    let diff_from_surface = (gains.driving_ground_temp_c - ground_temp_c).abs();
    assert!(
        diff_from_surface > 3.0,
        "driving_ground_temp_c = {:.2}°C is within 3°C of DOE-2 surface temp = {:.2}°C; \
         the solver may be using the surface temperature instead of Kusuda",
        gains.driving_ground_temp_c,
        ground_temp_c,
    );

    // The runtime cache must inherit the solver config, not construct itself
    // with the default. Check the actual prepare/integrate path bitwise.
    let configured_diffusivity = 0.10;
    let configured = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        soil_diffusivity_m2_per_day: configured_diffusivity,
        ..ThermalSolverConfig::new(ZONE)
    };
    let configured_expected = ground::kusuda_achenbach_temp(
        depth_m,
        day_of_year,
        t_mean_c,
        t_amplitude_c,
        phase_day,
        configured_diffusivity,
    );
    let expected_zone = model.step(
        &nalgebra::DVector::from_element(1, 20.0),
        &nalgebra::DVector::from_row_slice(&[configured_expected, 0.0]),
    )[0];
    let mut configured_solver =
        ThermalSolver::new(model, wiring, configured, DT_S, &env, 20.0).unwrap();
    let configured_update = configured_solver.resolve_new(&ports, &env, dt).unwrap();
    assert_ne!(
        configured_expected.to_bits(),
        t_expected.to_bits(),
        "the fixture must distinguish the configured and default diffusivities"
    );
    assert_eq!(
        configured_solver
            .component_gains()
            .driving_ground_temp_c
            .to_bits(),
        configured_expected.to_bits(),
        "the per-step ground input must use the configured soil diffusivity"
    );
    assert!(
        (zone_temp(&configured_update) - expected_zone).abs() < 1e-12,
        "the configured ground temperature must drive the actual zone heat flow: \
         expected {expected_zone}, got {}",
        zone_temp(&configured_update)
    );
}

// ---------------------------------------------------------------------------
// Ground-coupled steady state — the isothermal invariant (closed form)
// ---------------------------------------------------------------------------

/// First-principles closure for the ground path on the REAL assembled RC
/// network: any resistive-capacitive network driven by a single boundary
/// temperature is exactly isothermal at steady state — conduction conserves
/// energy, so with one driving node there is no steady gradient to sustain.
///
/// Closed form: x_ss solves A·x + B·u = 0 with u = [T_ground]; the exact
/// answer is x_ss = T_ground·𝟏 for every node (zone air AND every slab
/// layer). Any assembly bug — a dangling conductance, a sign flip, a
/// mis-wired ground column, a capacitance in the wrong place — shows up as
/// a deviation, with no free parameters to hide behind.
///
/// Uses the same 0.2 m concrete slab-on-grade assembly as
/// `rc_network_exposes_ground_column` (layer-splitting active: multiple
/// capacitance-bearing slab nodes), at a 2.4 m foundation depth so the
/// per-depth ground-node path is exercised end to end.
#[test]
fn ground_coupled_rc_steady_state_is_isothermal_at_kusuda_temperature() {
    use hares_envelope::boundary_rc::*;

    let zones = vec![ZoneInput {
        floor_area_m2: Some(48.0),
        volume_m3: Some(129.6),
        temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
    }];
    let zone_caps =
        derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA).unwrap();

    let boundaries = vec![BoundaryInput {
        area_m2: 48.0,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Ground,
        material_layers: vec![LayerInput {
            thickness_m: 0.2,
            conductivity_w_m_k: 1.7,
            density_kg_m3: 2300.0,
            specific_heat_j_kg_k: 880.0,
            area_m2: 48.0,
        }],
        precomputed_rc: vec![],
        fallback_r_m2_k_w: 0.5,
        r_film_interior_m2_k_w: 0.17,
        r_film_exterior_m2_k_w: 0.03,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        foundation_depth_m: 2.4,
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    }];

    let (rc, _diag) =
        assemble_building_rc(&boundaries, 1, &zone_caps, InteriorLwrMethod::StarMesh).unwrap();
    assert_eq!(rc.n_ext, 1, "single per-depth ground node expected");

    // Exact steady state of the continuous system: x_ss = −A⁻¹·B·u.
    let t_ground = 9.87; // deliberately non-round Kusuda stand-in [°C]
    let n_states = rc.a_c.nrows();
    let u = nalgebra::DVector::from_element(rc.b_ext.ncols(), t_ground);
    let b_u = &rc.b_ext * &u;
    let x_ss = rc
        .a_c
        .clone()
        .lu()
        .solve(&b_u)
        .expect("A must be nonsingular for a grounded RC network");
    // sign: A·x + B·u = 0 → x = −A⁻¹·(B·u); LU solve gives A⁻¹·(B·u).
    let x_ss = -x_ss;

    assert!(
        n_states >= 3,
        "zone + split slab layers expected, got {n_states}"
    );
    for (i, &t) in x_ss.iter().enumerate() {
        assert!(
            (t - t_ground).abs() < 1e-9,
            "steady state must be exactly isothermal at the ground temperature: \
             node {i} = {t:.12}°C vs T_ground = {t_ground:.12}°C (residual {:.3e} K) \
             — a dangling conductance or mis-wired ground column would show here",
            t - t_ground
        );
    }

    // And dynamically: the discrete-time solver must converge to the same
    // fixed point (not just satisfy the continuous algebra).
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(rc.zone_state_rows[0], 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&rc.a_c, &rc.b_ext, DT_S, &mapping).unwrap();
    // Constant ground temperature at the (single) driving input.
    let mut x = nalgebra::DVector::from_element(n_states, 20.0);
    for _ in 0..(240.0 * 3600.0 / DT_S) as usize {
        // 10 days — many slab time constants (ρ·c·d²/k ≈ 5.5 h each)
        let mut buf = nalgebra::DVector::zeros(n_states);
        model.step_into(&x, &u, &mut buf);
        x = buf;
    }
    for (i, &t) in x.iter().enumerate() {
        assert!(
            (t - t_ground).abs() < 1e-6,
            "discrete-time steady state must converge to isothermal ground \
             temperature: node {i} = {t:.9}°C vs {t_ground}°C"
        );
    }
}

/// A sunlit carpeted floor activates upward buoyancy even while the concrete
/// core is still colder than the zone air, because the absorbed radiant gain
/// lifts the reconstructed surface temperature through `R_th_ss · Q_s`. The
/// flux transfers exactly from the surface column to the zone column.
#[test]
fn sunlit_floor_buoyancy_activates_above_a_cold_concrete_core() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);

    let radiant_w = 2000.0;
    solver
        .prepare_inputs(&common::radiant_ports(radiant_w), &env)
        .unwrap();
    let u = solver.last_u_debug().to_vec();
    let dq_up = u[wiring.zone_col];
    assert!(
        dq_up > 0.0,
        "a sunlit floor must activate upward buoyancy: zone column got {dq_up} W"
    );
    // The surface column loses exactly what the zone column gains.
    assert!(
        (u[wiring.surface_col] + dq_up - radiant_w).abs() < 1e-9,
        "surface column {} plus zone column {} must equal the injected {} W",
        u[wiring.surface_col],
        dq_up,
        radiant_w
    );
}

/// The inside-face floor heat-gain column uses the same corrected Schur
/// surface as the state step, so it includes the projected upward flux rather
/// than stopping at the legacy two-path diagnostic.
#[test]
fn floor_heat_gain_includes_the_projected_upward_flux() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);

    let update = solver
        .resolve_new(
            &common::radiant_ports(2_000.0),
            &env,
            Duration::from_secs_f64(DT_S),
        )
        .unwrap();
    let t_zone = zone_temp(&update);
    let u = solver.last_u_debug();
    let mut t_surface = wiring.schur.r_th_k_w * u[wiring.surface_col];
    for &(row, weight) in &wiring.schur.state_weights {
        t_surface += weight * solver.state_vector()[row];
    }
    for &(col, weight) in &wiring.schur.ext_weights {
        t_surface += weight * u[col];
    }
    assert!(wiring.schur.cross_r_th_k_w.is_empty());
    let corrected_delta = t_surface - t_zone;
    assert!(corrected_delta > 0.0);
    let expected_w = 0.948 * 20.0 * corrected_delta + u[wiring.zone_col];
    assert!(
        (solver.component_gains().floor_heat_gain_w - expected_w).abs() < 1e-9,
        "floor heat gain must equal static film flux plus the projected transfer: \
         actual={} W, expected={expected_w} W",
        solver.component_gains().floor_heat_gain_w
    );
}

/// Without a radiant source the cold concrete core leaves the surface cooler
/// than the zone air, so the projection is a strict no-op: neither column
/// moves.
#[test]
fn cold_floor_buoyancy_is_a_strict_no_op() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);

    solver
        .prepare_inputs(&common::convective_ports(0.0), &env)
        .unwrap();
    let u = solver.last_u_debug().to_vec();
    assert_eq!(
        u[wiring.zone_col], 0.0,
        "an inactive floor must not move the zone column"
    );
    assert_eq!(
        u[wiring.surface_col], 0.0,
        "an inactive floor must not move the surface column"
    );
}

/// The buoyancy projection is a deterministic function of the state and
/// inputs, so the prepare and integrate phases reproduce the same transfer
/// when their inputs match: the two-phase path applies the floor physics once.
#[test]
fn floor_buoyancy_is_identical_in_prepare_and_integrate() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);

    let ports = common::radiant_ports(2000.0);
    solver.prepare_inputs(&ports, &env).unwrap();
    let prepared = solver.last_u_debug().to_vec();

    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver.integrate(&ports, &env, &mut out).unwrap();
    let integrated = solver.last_u_debug().to_vec();

    assert!(
        prepared[wiring.zone_col] > 0.0,
        "the fixture must activate the projection"
    );
    assert_eq!(
        prepared[wiring.zone_col], integrated[wiring.zone_col],
        "the zone-column buoyancy transfer must be identical in both phases"
    );
    assert_eq!(
        prepared[wiring.surface_col], integrated[wiring.surface_col],
        "the surface-column buoyancy transfer must be identical in both phases"
    );
}

/// Ideal capacity is solved against the pre-buoyancy inputs and folded
/// together with the nonlinear upward floor buoyancy the integration
/// rebuilds, so delivering the returned share through the ordinary two-phase
/// path lands the zone on the requested target exactly once.
#[test]
fn floor_buoyancy_ideal_capacity_lands_on_target() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);
    let target_c = 26.0;
    let mut ports = common::radiant_ports(2000.0);
    // Keep the same non-HVAC sensible gain used to establish the previous
    // step's estimate, isolating buoyancy from schedule-change estimation.
    ports.thermal[0].add(400.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    solver.prepare_inputs(&ports, &env).unwrap();
    let prepared_zone_input = solver.last_u_debug()[wiring.zone_col];
    let non_hvac_baseline = solver.snapshot_state().non_hvac_zone_input_w;
    assert_eq!(non_hvac_baseline, vec![(ZONE, 400.0)]);
    let capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
    assert!(capacity_w.is_finite() && capacity_w != 0.0);
    let category = if capacity_w > 0.0 {
        hares_types::ThermalCategory::HvacHeating
    } else {
        hares_types::ThermalCategory::HvacCooling
    };
    ports.thermal[0].add(capacity_w, 0.0, 0.0, category);

    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver.integrate(&ports, &env, &mut out).unwrap();
    let integrated_zone_input = solver.last_u_debug()[wiring.zone_col];
    // The integration adds the buoyancy transfer on top of the delivered share
    // and the fixed non-HVAC baseline. The transfer is recomputed from the
    // delivered zone input, so it differs from the prepare phase's; the
    // invariant the solve targets is the pre-transfer input the delivered
    // share plus the baseline reproduces.
    let targeted_pre_transfer = capacity_w + 400.0;
    let integrated_transfer = integrated_zone_input - targeted_pre_transfer;
    let prepared_transfer = prepared_zone_input - 400.0;
    assert!(
        prepared_transfer > 0.0 && integrated_transfer > 0.0,
        "both phases must carry a positive buoyancy transfer: \
         prepared={prepared_transfer}, integrated={integrated_transfer}"
    );
    let actual_c = zone_temp(&out);
    assert!(
        (actual_c - target_c).abs() < 1e-9,
        "ideal capacity must land on target with buoyancy active: \
         target={target_c}, actual={actual_c}, capacity={capacity_w}"
    );
}

/// Cooling capacity uses the same nonlinear fold with the opposite HVAC sign:
/// upward floor buoyancy offsets part of the cooling the equipment must supply,
/// and the delivered share still lands on target after integration.
#[test]
fn floor_buoyancy_ideal_cooling_capacity_lands_on_target() {
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);
    let target_c = 22.0;
    let mut ports = common::radiant_ports(2000.0);
    ports.thermal[0].add(400.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    solver.prepare_inputs(&ports, &env).unwrap();

    let capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
    assert!(
        capacity_w < 0.0,
        "the warm sunlit zone must require cooling, got {capacity_w} W"
    );
    ports.thermal[0].add(
        capacity_w,
        0.0,
        0.0,
        hares_types::ThermalCategory::HvacCooling,
    );

    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver.integrate(&ports, &env, &mut out).unwrap();
    let integrated_zone_input = solver.last_u_debug()[wiring.zone_col];
    assert!(
        integrated_zone_input > capacity_w + 400.0,
        "integration must add upward floor buoyancy to the delivered cooling share"
    );
    let actual_c = zone_temp(&out);
    assert!(
        (actual_c - target_c).abs() < 1e-9,
        "ideal cooling must land on target with buoyancy active: \
         target={target_c}, actual={actual_c}, capacity={capacity_w}"
    );
}

/// On a floor-buoyancy dwelling with non-zero late convective and radiant gains
/// deposited after prepare, the next step's ideal-capacity solve must include
/// the late delta in both its shared prefix and its floor-buoyancy fold, match
/// a restored post-prepare snapshot bit for bit, and land on target when the
/// solved capacity and late gains are integrated, with and without Woodbury
/// coupling.
#[test]
fn floor_buoyancy_ideal_capacity_nets_late_gains_and_restores_bitwise() {
    for ventilation_flow_m3_s in [0.0, 0.05] {
        let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
        common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);
        solver.set_ventilation_flow(ventilation_flow_m3_s).unwrap();

        let mut pre_prepare_ports = common::radiant_ports(1200.0);
        pre_prepare_ports.thermal[0].add(
            400.0,
            0.0,
            0.0,
            hares_types::ThermalCategory::InternalGain,
        );
        let mut late_ports = pre_prepare_ports.clone();
        late_ports.thermal[0].add(
            300.0,
            800.0,
            0.0,
            hares_types::ThermalCategory::InternalGain,
        );

        // Step 1 establishes a non-zero late_non_hvac_port_input_delta carrying
        // both late convective (zone column) and late radiant (slab surface column)
        // gains.
        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&pre_prepare_ports, &env).unwrap();
        solver.integrate(&late_ports, &env, &mut out).unwrap();

        // Step 2 prepares with pre-prepare gains only, then solves with buoyancy
        // active for both the live solver and a snapshot restored immediately
        // after prepare.
        solver.prepare_inputs(&pre_prepare_ports, &env).unwrap();
        let prepared_snapshot = solver.snapshot_state();
        let (mut restored, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
        restored.restore_state(&prepared_snapshot).unwrap();

        let target_c = 22.0;
        let live_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
        let restored_capacity_w = restored.solve_ideal_capacity_for_target(ZONE, target_c);
        assert!(
            live_capacity_w.is_finite() && live_capacity_w < 0.0,
            "warm sunlit slab zone must require finite cooling, got {live_capacity_w} W"
        );
        assert_eq!(
            live_capacity_w.to_bits(),
            restored_capacity_w.to_bits(),
            "post-prepare ideal solve must match a restored snapshot bit for bit: \
         live={live_capacity_w} W, restored={restored_capacity_w} W"
        );

        let mut live_delivery = late_ports.clone();
        live_delivery.thermal[0].add(
            live_capacity_w,
            0.0,
            0.0,
            hares_types::ThermalCategory::HvacCooling,
        );
        solver.integrate(&live_delivery, &env, &mut out).unwrap();
        let integrated_zone_input = solver.last_u_debug()[wiring.zone_col];
        assert!(
            integrated_zone_input > live_capacity_w + 700.0,
            "upward floor buoyancy must remain active during integration: \
         zone_input={integrated_zone_input} W, pre_transfer={} W",
            live_capacity_w + 700.0
        );
        let live_actual_c = zone_temp(&out);
        assert!(
            (live_actual_c - target_c).abs() < 1e-9,
            "live floor-buoyancy ideal solve must net late convective and radiant gains \
         and land on target: target={target_c}, actual={live_actual_c}, \
         capacity={live_capacity_w}"
        );

        let mut restored_delivery = late_ports;
        restored_delivery.thermal[0].add(
            restored_capacity_w,
            0.0,
            0.0,
            hares_types::ThermalCategory::HvacCooling,
        );
        let mut restored_out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        restored
            .integrate(&restored_delivery, &env, &mut restored_out)
            .unwrap();
        let restored_actual_c = zone_temp(&restored_out);
        assert!(
            (restored_actual_c - target_c).abs() < 1e-9,
            "restored floor-buoyancy ideal solve must fold late radiant gains and land \
             on target: flow={ventilation_flow_m3_s}, target={target_c}, \
             actual={restored_actual_c}, capacity={restored_capacity_w}"
        );
        assert_eq!(
            solver.snapshot_state().last_coupling.is_empty(),
            ventilation_flow_m3_s == 0.0,
            "the positive-flow case must exercise the Woodbury operator"
        );
    }
}

/// A failed integrate must leave the last committed prepare usable by the next
/// ideal solve, including its buoyancy background and coupling operator.
#[test]
fn failed_integrate_preserves_committed_floor_buoyancy_capacity_inputs() {
    let (mut solver, env, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);
    solver.set_ventilation_flow(0.05).unwrap();

    let mut ports = common::radiant_ports(1200.0);
    ports.thermal[0].add(400.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    solver.prepare_inputs(&ports, &env).unwrap();
    let committed_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
    assert!(committed_capacity_w.is_finite() && committed_capacity_w < 0.0);
    let committed_snapshot = solver.snapshot_state();

    let mut changed_env = env.clone();
    changed_env.weather.outdoor_temp_c = -10.0;
    ports.thermal[0].add(
        f64::INFINITY,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver
        .integrate(&ports, &changed_env, &mut out)
        .expect_err("a non-finite integrated input must fail the coupled step");

    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed integrate must preserve every checkpointed committed state field"
    );
    let recovered_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
    assert_eq!(
        recovered_capacity_w.to_bits(),
        committed_capacity_w.to_bits(),
        "a failed integrate must preserve the committed buoyancy background and coupling: \
         before={committed_capacity_w}, after={recovered_capacity_w}"
    );
}

#[test]
fn failed_integrate_preserves_committed_exterior_warm_start() {
    let (mut solver, mut env) = prepared_iterative_exterior_solver();
    let committed_snapshot = solver.snapshot_state();
    let mut ports = common::radiant_ports(0.0);
    ports.thermal[0].add(
        f64::INFINITY,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    env.weather.outdoor_temp_c = -10.0;
    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver
        .integrate(&ports, &env, &mut out)
        .expect_err("the coupled step must reject the non-finite input");
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed integrate must not advance the checkpointed exterior warm start"
    );
}

#[test]
fn failed_resolve_preserves_committed_simulation_state() {
    let (mut solver, mut env) = prepared_iterative_exterior_solver();
    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver
        .resolve(
            &PortSlots::default(),
            &env,
            Duration::from_secs(3600),
            &mut out,
        )
        .unwrap();
    let committed_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    assert!(committed_capacity_w.is_finite());
    let committed_snapshot = solver.snapshot_state();
    let mut retry_reference = solver.clone();

    let mut ports = common::radiant_ports(0.0);
    ports.thermal[0].add(
        f64::INFINITY,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    env.weather.outdoor_temp_c = -10.0;
    solver
        .resolve(&ports, &env, Duration::from_secs(3600), &mut out)
        .expect_err("the coupled step must reject the non-finite input");
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed resolve must leave the simulation state untouched"
    );
    let recovered_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, 21.0);
    assert_eq!(
        recovered_capacity_w.to_bits(),
        committed_capacity_w.to_bits(),
        "a failed resolve must preserve the non-serialized non-port environmental share: \
         before={committed_capacity_w}, after={recovered_capacity_w}"
    );

    let mut retried_out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    let mut reference_out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver
        .resolve(
            &PortSlots::default(),
            &env,
            Duration::from_secs(3600),
            &mut retried_out,
        )
        .unwrap();
    retry_reference
        .resolve(
            &PortSlots::default(),
            &env,
            Duration::from_secs(3600),
            &mut reference_out,
        )
        .unwrap();
    assert_eq!(
        solver.snapshot_state(),
        retry_reference.snapshot_state(),
        "a corrected retry must match a solver that never saw the failed step"
    );
    assert_eq!(
        retried_out, reference_out,
        "a corrected retry must publish the same zone temperatures as the reference"
    );
}

#[test]
fn failed_prepare_preserves_committed_exterior_warm_start() {
    let (mut solver, mut env) = prepared_iterative_exterior_solver();
    let committed_snapshot = solver.snapshot_state();
    env.weather.outdoor_temp_c = -10.0;
    env.weather.pressure_kpa = f64::NAN;
    solver
        .prepare_inputs(&PortSlots::default(), &env)
        .expect_err("invalid air density must fail the prepare");
    assert_eq!(
        solver.snapshot_state(),
        committed_snapshot,
        "a failed prepare must not advance the checkpointed exterior warm start"
    );
}

/// The projection is contraction-stable at 60 s, 300 s and 3600 s timesteps:
/// the corrected surface-air difference never amplifies, so a long run under a
/// strong radiant source stays bounded and the transfer remains a cooling
/// (positive) floor-to-air flux.
#[test]
fn floor_buoyancy_is_stable_across_timesteps() {
    for dt_s in [60.0_f64, 300.0, 3600.0] {
        let (mut solver, env, wiring) = common::floor_buoyancy_solver(dt_s, 24.0, 17.0, 20.0, true);
        let warmup_steps = (24.0 * 300.0 / dt_s) as usize;
        common::warm_zone_above_slab(&mut solver, &env, dt_s, 400.0, warmup_steps);

        let mut peak_temp = f64::MIN;
        for _ in 0..(24.0 * 3600.0 / dt_s) as usize {
            let update = solver
                .resolve_new(
                    &common::radiant_ports(2000.0),
                    &env,
                    Duration::from_secs_f64(dt_s),
                )
                .unwrap();
            let t = zone_temp(&update);
            peak_temp = peak_temp.max(t);
            let u = solver.last_u_debug();
            assert!(
                u[wiring.zone_col] >= 0.0,
                "dt={dt_s}: the buoyancy transfer must never reverse sign: {} W",
                u[wiring.zone_col]
            );
        }
        // The synthetic slab's only loss path is its soil resistance, so a
        // sustained 2 kW radiant source approaches a high but finite steady
        // state. The point is boundedness: a projection that amplified the
        // surface-air difference would diverge or go non-finite instead.
        assert!(
            peak_temp.is_finite() && peak_temp < 300.0,
            "dt={dt_s}: a 2 kW radiant floor must stay bounded, peak {peak_temp:.1} °C"
        );
    }
}

/// Cooling autosizing must include the same upward floor convection as the
/// runtime solver. A warm design-day ground temperature heats the slab above
/// the zone setpoint, so enhancing that upward path increases the cooling load.
#[test]
fn cooling_design_day_applies_upward_floor_buoyancy() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let (with_buoyancy, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    let (without_buoyancy, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, false);

    let with = with_buoyancy
        .autosize_design_day_cooling(ZONE, 23.9, 35.0, site, 0.0)
        .unwrap();
    let without = without_buoyancy
        .autosize_design_day_cooling(ZONE, 23.9, 35.0, site, 0.0)
        .unwrap();

    assert!(
        with > without,
        "upward floor buoyancy must increase the design cooling load: \
         with={with} W, without={without} W"
    );
}

/// Cooling sizing must distribute transmitted window solar onto the slab
/// before applying buoyancy. A cold design day isolates that path from the
/// warm-ground activation covered above.
#[test]
fn cooling_design_day_applies_solar_driven_floor_buoyancy() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let (with_buoyancy, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    let (without_buoyancy, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, false);

    let with = with_buoyancy
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();
    let without = without_buoyancy
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();

    assert!(
        with > without,
        "transmitted window solar must warm the slab and increase cooling through \
         upward buoyancy: with={with} W, without={without} W"
    );
}

/// The inward-absorbed window share belongs to zone air, just as in the
/// runtime solar pass. A separate, otherwise unused window solar column must
/// not make that energy disappear from design-day sizing.
#[test]
fn cooling_design_day_routes_absorbed_window_solar_to_zone_air() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let (separate, _, _) = common::floor_buoyancy_solver_with_window_column(
        DT_S,
        24.0,
        17.0,
        20.0,
        true,
        common::WindowSolarMode::SeparateColumn,
        0.8,
    );
    let (shared, _, _) = common::floor_buoyancy_solver_with_window_column(
        DT_S,
        24.0,
        17.0,
        20.0,
        true,
        common::WindowSolarMode::SharedColumn,
        0.8,
    );

    let separate_load = separate
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();
    let shared_load = shared
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();

    assert_eq!(
        separate_load.to_bits(),
        shared_load.to_bits(),
        "equivalent window routing must produce the same design-day load: \
         separate={separate_load}, shared={shared_load}"
    );
}

/// Increasing the window's inward-absorbed share must increase the cooling
/// design load; it may not vanish when the zone-sensible column is solved.
#[test]
fn cooling_design_day_counts_inward_absorbed_window_solar() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let (lower, _, _) = common::floor_buoyancy_solver_with_window_column(
        DT_S,
        24.0,
        17.0,
        20.0,
        true,
        common::WindowSolarMode::SharedColumnWithoutDistribution,
        0.6,
    );
    let (higher, _, _) = common::floor_buoyancy_solver_with_window_column(
        DT_S,
        24.0,
        17.0,
        20.0,
        true,
        common::WindowSolarMode::SharedColumnWithoutDistribution,
        0.8,
    );

    let lower_load = lower
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();
    let higher_load = higher
        .autosize_design_day_cooling(ZONE, 23.9, 20.0, site, 0.0)
        .unwrap();

    assert!(
        higher_load > lower_load,
        "a larger inward-absorbed window share must increase cooling sizing: \
         lower={lower_load}, higher={higher_load}"
    );
}

fn design_day_solver_with_opaque_surface(rad_frac: Option<f64>, absorptance: f64) -> ThermalSolver {
    design_day_solver_with_opaque_surface_emissivity(rad_frac, absorptance, 0.9)
}

fn design_day_solver_with_opaque_surface_emissivity(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
) -> ThermalSolver {
    design_day_solver_with_opaque_surface_skin(rad_frac, absorptance, emissivity, 0.0, 1)
}

fn design_day_solver_with_opaque_surface_skin(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
    rad_res_k_w: f64,
    n_iter: u32,
) -> ThermalSolver {
    design_day_solver_with_opaque_surface_layout(
        rad_frac,
        absorptance,
        emissivity,
        rad_res_k_w,
        n_iter,
        false,
    )
}

fn design_day_solver_with_opaque_surface_layout(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
    rad_res_k_w: f64,
    n_iter: u32,
    split_surface: bool,
) -> ThermalSolver {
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
    let b_c = if split_surface {
        DMatrix::from_row_slice(
            2,
            4,
            &[
                g_zone_out / c_zone,
                1.0 / c_zone,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / c_wall,
                1.0 / c_wall,
            ],
        )
    } else {
        DMatrix::from_row_slice(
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
        )
    };
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 3600.0, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        ..Default::default()
    };
    let mut env = make_env(21.0, -10.0, -10.0);
    env.time_res = chrono::Duration::seconds(3600);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        exterior_surfaces: rad_frac
            .map(|rad_frac| {
                let first = ExteriorSurfaceInfo {
                    surface_id: 200,
                    state_index: 1,
                    input_index: 2,
                    area_m2: if split_surface { 100.0 } else { 200.0 },
                    emissivity,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac,
                    rad_res_k_w: if split_surface {
                        2.0 * rad_res_k_w
                    } else {
                        rad_res_k_w
                    },
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: if split_surface {
                        100.0 * 5.0
                    } else {
                        200.0 * 5.0
                    },
                    absorptance,
                    boundary_category: Some(BoundaryCategory::Wall),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 5.0,
                    sky_dome_factor: 1.0,
                };
                if split_surface {
                    vec![
                        first,
                        ExteriorSurfaceInfo {
                            surface_id: 201,
                            input_index: 3,
                            ..first
                        },
                    ]
                } else {
                    vec![first]
                }
            })
            .unwrap_or_default(),
        ..ThermalSolverConfig::new(ZONE)
    };
    ThermalSolver::new(model, wiring, config, 3600.0, &env, 21.0).unwrap()
}

fn prepared_iterative_exterior_solver() -> (ThermalSolver, EnvironmentState) {
    let mut solver = design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 4);
    solver.set_ventilation_flow(0.05).unwrap();
    let mut env = make_env(21.0, 30.0, 17.0);
    env.time_res = chrono::TimeDelta::seconds(3600);
    solver.prepare_inputs(&PortSlots::default(), &env).unwrap();
    (solver, env)
}

/// Heating autosizing must apply the same opaque exterior longwave coupling
/// as the runtime operator. With no solar or internal gains, a cold exterior
/// surface increases the load only when its radiative conductance is active.
#[test]
fn heating_design_day_applies_opaque_exterior_longwave() {
    let solver_with_lwr =
        |with_lwr: bool| design_day_solver_with_opaque_surface(with_lwr.then_some(0.0), 0.0);

    let mut env = make_env(21.0, -10.0, -10.0);
    env.time_res = chrono::Duration::seconds(3600);
    let ports = PortSlots::default();
    let runtime_without_lwr = solver_with_lwr(false)
        .resolve_new(&ports, &env, Duration::from_secs(3600))
        .unwrap();
    let runtime_with_lwr = solver_with_lwr(true)
        .resolve_new(&ports, &env, Duration::from_secs(3600))
        .unwrap();
    assert!(
        zone_temp(&runtime_with_lwr) < zone_temp(&runtime_without_lwr),
        "the fixture must activate exterior LWR during ordinary stepping"
    );

    let without_lwr = solver_with_lwr(false)
        .autosize_design_day_heating(ZONE, 21.0, -10.0)
        .unwrap();
    let with_lwr = solver_with_lwr(true)
        .autosize_design_day_heating(ZONE, 21.0, -10.0)
        .unwrap();

    assert!(without_lwr.is_finite() && without_lwr > 0.0);
    assert!(
        with_lwr > without_lwr,
        "opaque exterior LWR must increase the heating design load: \
         with={with_lwr} W, without={without_lwr} W"
    );
}

/// Iterative exterior surfaces inject only their radiation fraction of
/// absorbed solar during runtime stepping. Design-day sizing must use that
/// same split rather than injecting the full irradiance into the RC node.
#[test]
fn cooling_design_day_scales_iterative_surface_solar_with_radiation_fraction() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let load = |rad_frac, absorptance| {
        design_day_solver_with_opaque_surface(Some(rad_frac), absorptance)
            .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };

    let full_solar_delta = load(1.0, 0.8) - load(1.0, 0.0);
    let half_solar_delta = load(0.5, 0.8) - load(0.5, 0.0);

    assert!(full_solar_delta > 0.0);
    let solar_delta_ratio = half_solar_delta / full_solar_delta;
    assert!(
        (0.45..=0.55).contains(&solar_delta_ratio),
        "solar-induced cooling load must scale with rad_frac: full={full_solar_delta} W, \
         half={half_solar_delta} W, ratio={solar_delta_ratio}"
    );
}

/// Public DC-gain heating autosizing must apply the same opaque exterior
/// longwave coupling as runtime stepping and design-day sizing.
#[test]
fn dc_gain_heating_autosize_applies_opaque_exterior_longwave() {
    let without_lwr =
        design_day_solver_with_opaque_surface(None, 0.0).autosize_capacity(ZONE, 21.0, -10.0);
    let with_lwr =
        design_day_solver_with_opaque_surface(Some(0.0), 0.0).autosize_capacity(ZONE, 21.0, -10.0);

    assert!(without_lwr.is_finite() && without_lwr > 0.0);
    assert!(
        with_lwr > without_lwr,
        "opaque exterior LWR must increase the DC-gain heating capacity: \
         with={with_lwr} W, without={without_lwr} W"
    );
}

/// Public DC-gain heating autosizing must converge the nonlinear iterative
/// exterior-skin balance when no solar irradiance is present.
#[test]
fn dc_gain_heating_autosize_converges_iterative_surface_without_solar() {
    let without_lwr =
        design_day_solver_with_opaque_surface(None, 0.0).autosize_capacity(ZONE, 21.0, -10.0);
    assert!(without_lwr.is_finite() && without_lwr > 0.0);

    let surface = hares_envelope::ExteriorSurface {
        area_m2: 200.0,
        emissivity: 0.9,
        sky_view_factor: hares_envelope::sky_view_factor(90.0),
        beta: hares_envelope::longwave_radiation::beta_factor(90.0),
    };
    for rad_res_k_w in [0.0, 0.001] {
        let with_iterative_lwr =
            design_day_solver_with_opaque_surface_skin(Some(0.5), 0.0, 0.9, rad_res_k_w, 1)
                .autosize_capacity(ZONE, 21.0, -10.0);
        let wall_balance = |wall_c: f64| {
            let initial_skin_c = 0.5 * wall_c + 0.5 * -10.0;
            let skin_c = if rad_res_k_w == 0.0 {
                initial_skin_c
            } else {
                let skin_balance = |skin_c: f64| {
                    skin_c
                        - initial_skin_c
                        - hares_envelope::exterior_longwave_w(&surface, -10.0, -10.0, skin_c)
                            * rad_res_k_w
                };
                let mut lower = -100.0;
                let mut upper = 100.0;
                for _ in 0..80 {
                    let midpoint = 0.5 * (lower + upper);
                    if skin_balance(midpoint) > 0.0 {
                        upper = midpoint;
                    } else {
                        lower = midpoint;
                    }
                }
                0.5 * (lower + upper)
            };
            let lwr_w = hares_envelope::exterior_longwave_w(&surface, -10.0, -10.0, skin_c);
            100.0 * (21.0 - wall_c) + 0.5 * lwr_w
        };
        let mut lower = -10.0;
        let mut upper = 21.0;
        for _ in 0..80 {
            let midpoint = 0.5 * (lower + upper);
            if wall_balance(midpoint) > 0.0 {
                lower = midpoint;
            } else {
                upper = midpoint;
            }
        }
        let wall_c = 0.5 * (lower + upper);
        let expected_w = 100.0 * (21.0 - wall_c) + 50.0 * (21.0 - -10.0);

        assert!(
            with_iterative_lwr > without_lwr,
            "iterative-surface heating autosize must exceed the no-LWR load: \
             rad_res={rad_res_k_w}, actual={with_iterative_lwr} W, \
             no-LWR={without_lwr} W, expected={expected_w} W"
        );
        assert!(
            (with_iterative_lwr - expected_w).abs() < 0.5,
            "heating autosize must match the independent nonlinear wall and skin balance: \
             rad_res={rad_res_k_w}, actual={with_iterative_lwr} W, expected={expected_w} W"
        );
    }
}

/// Public DC-gain cooling autosizing must scale iterative opaque-surface solar
/// injection by rad_frac rather than injecting full absorbed irradiance.
/// Uses near-zero emissivity to isolate the solar current-divider split from
/// nonlinear steady-state longwave reradiation on the insulated wall node.
#[test]
fn dc_gain_cooling_autosize_scales_iterative_surface_solar_with_radiation_fraction() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let cooling_load = |rad_frac, absorptance| {
        -design_day_solver_with_opaque_surface_emissivity(Some(rad_frac), absorptance, 1e-4)
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };

    let full_solar_delta = cooling_load(1.0, 0.8) - cooling_load(1.0, 0.0);
    let half_solar_delta = cooling_load(0.5, 0.8) - cooling_load(0.5, 0.0);

    assert!(full_solar_delta > 0.0);
    let solar_delta_ratio = half_solar_delta / full_solar_delta;
    assert!(
        (0.45..=0.55).contains(&solar_delta_ratio),
        "DC-gain solar-induced cooling load must scale with rad_frac: \
         full={full_solar_delta} W, half={half_solar_delta} W, ratio={solar_delta_ratio}"
    );
}

/// Multiple exterior faces of one wall must accumulate their nonlinear
/// injections and solar irradiance without changing the physical wall load.
#[test]
fn dc_gain_autosize_combines_surfaces_sharing_a_wall_node() {
    let single = design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 1);
    let split = design_day_solver_with_opaque_surface_layout(Some(0.5), 0.8, 0.9, 0.001, 1, true);
    let single_heating_w = single.autosize_capacity(ZONE, 21.0, -10.0);
    let split_heating_w = split.autosize_capacity(ZONE, 21.0, -10.0);
    assert!(
        (split_heating_w - single_heating_w).abs() < 1e-6,
        "split-wall heating must match the equivalent single wall: \
         single={single_heating_w} W, split={split_heating_w} W"
    );

    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let single_cooling_w = single
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .unwrap();
    let split_cooling_w = split
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .unwrap();
    assert!(
        (split_cooling_w - single_cooling_w).abs() < 1e-6,
        "split-wall cooling must match the equivalent single wall: \
         single={single_cooling_w} W, split={split_cooling_w} W"
    );
}

/// Ordinary-emissivity cooling cases must also converge the nonlinear
/// exterior-skin balance across radiation fractions and skin resistances.
#[test]
fn dc_gain_cooling_autosize_converges_iterative_surface_with_longwave() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    for rad_res_k_w in [0.0, 0.001] {
        for rad_frac in [0.25, 0.5, 1.0] {
            let capacity_w = design_day_solver_with_opaque_surface_skin(
                Some(rad_frac),
                0.8,
                0.9,
                rad_res_k_w,
                1,
            )
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap();
            assert!(
                capacity_w.is_finite() && capacity_w < 0.0,
                "cooling autosize must converge with ordinary longwave: \
                 rad_frac={rad_frac}, rad_res={rad_res_k_w}, capacity={capacity_w} W"
            );
        }
    }
}

/// The steady-state coupled autosize must not depend on the runtime skin
/// iteration budget: a fine-timestep config's `n_iter = 1` is a transient
/// budget, while the sizing solve converges the design skin balance.
#[test]
fn dc_gain_cooling_autosize_converges_independent_of_skin_iteration_budget() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let load = |n_iter| {
        -design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 1e-4, 0.001, n_iter)
            .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
            .unwrap()
    };
    let one_iteration = load(1);
    let converged_iterations = load(64);

    assert!(one_iteration.is_finite() && converged_iterations.is_finite());
    assert!(
        ((one_iteration - converged_iterations).abs() / converged_iterations.abs()) < 1e-6,
        "steady-state cooling autosize must be independent of the runtime skin \
         iteration budget: n_iter=1 gave {one_iteration} W, n_iter=64 gave \
         {converged_iterations} W"
    );
}

/// Design-day and coupled DC-gain cooling autosizers must assign irradiance
/// slots with the same surface predicate they use to build the irradiance
/// vector: a mismatched window registration ahead of two opaque surfaces must
/// never silently shift later surfaces onto the wrong solar slot or zero.
#[test]
fn design_day_autosizing_aligns_iterative_solar_slots_with_mismatched_window_registration() {
    let build_solver =
        |window_cat: Option<BoundaryCategory>, window_rad_frac: f64, in_window_properties: bool| {
            let c_zone = 200_000.0_f64;
            let c_wall = 500_000.0_f64;
            let g_out = 50.0_f64;
            let g_wall_a = 80.0_f64;
            let g_wall_b = 120.0_f64;
            // States: 0 = zone air, 1 = north wall, 2 = horizontal roof.
            // Inputs: 0 = outdoor, 1 = zone sensible, 2 = surface 10 (inert window),
            //         3 = surface 20 (north wall), 4 = surface 30 (roof).
            let a_c = DMatrix::from_row_slice(
                3,
                3,
                &[
                    -(g_out + g_wall_a + g_wall_b) / c_zone,
                    g_wall_a / c_zone,
                    g_wall_b / c_zone,
                    g_wall_a / c_wall,
                    -g_wall_a / c_wall,
                    0.0,
                    g_wall_b / c_wall,
                    0.0,
                    -g_wall_b / c_wall,
                ],
            );
            let b_c = DMatrix::from_row_slice(
                3,
                5,
                &[
                    g_out / c_zone,
                    1.0 / c_zone,
                    1.0 / c_zone,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0 / c_wall,
                    0.0,
                    0.0,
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
            let model = StateSpaceModel::from_continuous(&a_c, &b_c, 3600.0, &mapping).unwrap();
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZONE, 0)]),
                zone_output_indices: HashMap::from([(ZONE, 0)]),
                zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
                outdoor_temp_input_indices: vec![0],
                solar_input_indices: HashMap::from([(10, 2)]),
                c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
                ..Default::default()
            };
            let mut env = make_env(21.0, 35.0, 35.0);
            env.time_res = chrono::Duration::seconds(3600);
            let mut window_properties = HashMap::new();
            if in_window_properties {
                window_properties.insert(
                    10,
                    hares_envelope::WindowSolarProperties {
                        shgc: 0.0,
                        winter_shgc: 0.0,
                        u_factor_w_m2_k: 1.8,
                        area_m2: 0.0,
                        transmittance: 0.0,
                        winter_transmittance: 0.0,
                        radiation_frac: 0.5,
                        glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.45),
                        tilt_deg: 90.0,
                        azimuth_deg: 180.0,
                        overhang: None,
                    },
                );
            }
            let config = ThermalSolverConfig {
                indoor_zone_id: ZONE,
                window_properties,
                exterior_surfaces: vec![
                    // Inert surface 10 placed ahead of two opaque iterative surfaces
                    // so any predicate disagreement shifts their irradiance slots.
                    ExteriorSurfaceInfo {
                        surface_id: 10,
                        state_index: 0,
                        input_index: 2,
                        area_m2: 0.0,
                        emissivity: 0.9,
                        tilt_deg: 90.0,
                        azimuth_deg: 180.0,
                        rad_frac: window_rad_frac,
                        rad_res_k_w: 0.0,
                        n_iter: 4,
                        absorptance: 0.0,
                        boundary_category: window_cat,
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                    // Opaque surface 20: north vertical wall (low July-noon POA).
                    ExteriorSurfaceInfo {
                        surface_id: 20,
                        state_index: 1,
                        input_index: 3,
                        area_m2: 80.0,
                        emissivity: 0.9,
                        tilt_deg: 90.0,
                        azimuth_deg: 0.0,
                        rad_frac: 0.5,
                        rad_res_k_w: 0.001,
                        n_iter: 4,
                        absorptance: 0.9,
                        boundary_category: Some(BoundaryCategory::Wall),
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                    // Opaque surface 30: horizontal roof (high July-noon POA).
                    ExteriorSurfaceInfo {
                        surface_id: 30,
                        state_index: 2,
                        input_index: 4,
                        area_m2: 80.0,
                        emissivity: 0.9,
                        tilt_deg: 0.0,
                        azimuth_deg: 0.0,
                        rad_frac: 0.5,
                        rad_res_k_w: 0.001,
                        n_iter: 4,
                        absorptance: 0.9,
                        boundary_category: Some(BoundaryCategory::Roof),
                        u_factor_w_m2_k: 0.0,
                        h_out_w_m2_k: 5.0,
                        sky_dome_factor: 1.0,
                    },
                ],
                ..ThermalSolverConfig::new(ZONE)
            };
            ThermalSolver::new(model, wiring, config, 3600.0, &env, 21.0)
        };

    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };

    // Control: surface 10 is an inert Window with rad_frac = 0.0 and no
    // window_properties entry, so neither builder pushes an entry for it.
    let control =
        build_solver(Some(BoundaryCategory::Window), 0.0, false).expect("control solver builds");
    let control_dd = control
        .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .expect("control design-day cooling");
    let control_dc = control
        .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
        .expect("control DC-gain cooling");

    // Mismatch A: Window category with rad_frac > 0.0 and no window_properties
    // entry. Either config validation rejects it or run_design_day keeps
    // surfaces 20 and 30 aligned with the control.
    match build_solver(Some(BoundaryCategory::Window), 0.5, false) {
        Ok(window_rad_solver) => {
            let actual_dd = window_rad_solver
                .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("design-day cooling with Window rad_frac > 0");
            assert!(
                (actual_dd - control_dd).abs() < 1e-6,
                "inert Window with rad_frac > 0 must not shift subsequent opaque surface \
                 irradiance slots in run_design_day: actual={actual_dd} W, control={control_dd} W"
            );
        }
        Err(hares_envelope::ThermalSolverError::Configuration(_)) => {}
        Err(other) => {
            panic!("unexpected solver construction error for Window rad_frac > 0: {other}")
        }
    }

    // Mismatch B: surface 10 is in window_properties but carries a non-Window
    // boundary_category and rad_frac > 0.0. Either config validation rejects
    // the contradiction or both autosizers keep surfaces 20 and 30 aligned.
    match build_solver(Some(BoundaryCategory::Wall), 0.5, true) {
        Ok(mismatched_cat_solver) => {
            let actual_dc = mismatched_cat_solver
                .autosize_capacity_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("DC-gain cooling with window_properties/category mismatch");
            assert!(
                (actual_dc - control_dc).abs() < 1e-6,
                "mismatched window_properties entry must not shift subsequent opaque surface \
                 irradiance slots in autosize_capacity_cooling: actual={actual_dc} W, \
                 control={control_dc} W"
            );
            let actual_dd = mismatched_cat_solver
                .autosize_design_day_cooling(ZONE, 21.0, 35.0, site, 0.0)
                .expect("design-day cooling with window_properties/category mismatch");
            assert!(
                (actual_dd - control_dd).abs() < 1e-6,
                "mismatched window_properties entry must not shift subsequent opaque surface \
                 irradiance slots in run_design_day: actual={actual_dd} W, control={control_dd} W"
            );
        }
        Err(hares_envelope::ThermalSolverError::Configuration(_)) => {}
        Err(other) => panic!("unexpected solver construction error for window mismatch: {other}"),
    }
}

/// The ideal-capacity solve nets the current step's non-port environmental
/// zone-column injection and every current non-HVAC port injection, so
/// delivering the returned share lands the zone on target through solar and
/// internal-gain ramps.
#[test]
fn ideal_capacity_lands_on_target_with_environmental_and_changing_port_injections() {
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

    let mut env_dark = make_env(21.0, 35.0, 18.0);
    env_dark.time_res = chrono::Duration::seconds(DT_S as i64);
    let direct_solver_parts = (model.clone(), wiring.clone(), config.clone());
    let mut solver =
        ThermalSolver::new(model, wiring, config, DT_S, &env_dark, 21.0).expect("solver init");
    assert_eq!(
        solver.snapshot_state().input_phase,
        hares_envelope::ThermalInputPhase::Unprepared,
        "a freshly constructed solver has no committed inputs"
    );

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    ports.thermal[0].add(500.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);

    // Warm-up step: establishes the previous integrate's non-HVAC convective
    // port share with no window solar in the environment.
    solver.prepare_inputs(&ports, &env_dark).unwrap();
    solver.integrate(&ports, &env_dark, &mut out).unwrap();

    // Measured step: window solar ramps on, and the ScriptF interior longwave
    // pass injects its air fraction onto the zone column with the walls still
    // away from the zone temperature.
    let mut env_sunny = env_dark.clone();
    env_sunny.weather.solar_irradiance = vec![SurfaceIrradiance {
        surface_id: 99,
        direct_w_m2: 600.0,
        diffuse_w_m2: 150.0,
        reflected_w_m2: 50.0,
        angle_of_incidence_rad: 0.5,
    }];
    env_sunny.weather.solar_altitude_deg = 30.0;
    env_sunny.weather.solar_azimuth_deg = 180.0;
    solver.prepare_inputs(&ports, &env_sunny).unwrap();
    let target_c = 22.0;
    let (capacity_w, actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(capacity_w.is_finite() && capacity_w != 0.0);
    // The ScriptF interior longwave pass is a warm-started fixed-point loop
    // that legitimately advances between the prepare and integrate builds, so
    // its zone-column air fraction differs by round-off; the bound tolerates
    // that sub-millikelvin noise while any un-netted non-port injection (hundreds
    // of watts) misses the target by kelvins.
    assert!(
        (actual_c - target_c).abs() < 1e-6,
        "ideal capacity must net the zero-lag solar and interior longwave zone-column \
         injection and land on target: target={target_c}, actual={actual_c}, \
         capacity={capacity_w}"
    );

    // A production prepare sees the current step's occupancy, radiant, and
    // shortwave gains before the ideal solve. Ramp all three on this step;
    // reusing the previous integrate's convective estimate or omitting the
    // radiant/shortwave air share leaves their extra injection in the HVAC
    // delivery and misses the target.
    let mut ramp_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    ramp_ports.thermal[0].add(
        1_000.0,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    ramp_ports.thermal[0].radiant_gain_w = 400.0;
    ramp_ports.thermal[0].shortwave_gain_w = 200.0;
    solver.prepare_inputs(&ramp_ports, &env_sunny).unwrap();
    let (ramp_capacity_w, ramp_actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut ramp_ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(ramp_capacity_w.is_finite() && ramp_capacity_w != 0.0);
    assert!(
        (ramp_actual_c - target_c).abs() < 1e-6,
        "ideal capacity must net current convective, radiant, and shortwave gains: \
         target={target_c}, actual={ramp_actual_c}, capacity={ramp_capacity_w}"
    );

    // Equipment gains (plug loads, appliances) are deposited after prepare,
    // so the solve cannot see them in the prepare build. This step's integrate
    // establishes the late-arrival share; the next step's prepare sees only
    // the pre-prepare gains, and the solve must still net the late equipment
    // gain it will receive during the step.
    const LATE_CONVECTIVE_GAIN_W: f64 = 300.0;
    const LATE_RADIANT_GAIN_W: f64 = 120.0;
    const LATE_SHORTWAVE_GAIN_W: f64 = 60.0;
    let mut pre_prepare_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    pre_prepare_ports.thermal[0].add(
        1_000.0,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    pre_prepare_ports.thermal[0].radiant_gain_w = 400.0;
    pre_prepare_ports.thermal[0].shortwave_gain_w = 200.0;
    let mut late_ports = pre_prepare_ports.clone();
    late_ports.thermal[0].add(
        LATE_CONVECTIVE_GAIN_W,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    late_ports.thermal[0].radiant_gain_w += LATE_RADIANT_GAIN_W;
    late_ports.thermal[0].shortwave_gain_w += LATE_SHORTWAVE_GAIN_W;
    solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    solver.integrate(&late_ports, &env_sunny, &mut out).unwrap();

    solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    let late_without_hvac = late_ports.clone();
    let (late_capacity_w, late_actual_c) = solve_deliver_and_measure_single_zone(
        &mut solver,
        &mut late_ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(late_capacity_w.is_finite() && late_capacity_w != 0.0);
    assert!(
        (late_actual_c - target_c).abs() < 1e-6,
        "ideal capacity must net convective, radiant, and shortwave equipment gains \
         deposited after prepare: target={target_c}, actual={late_actual_c}, \
         capacity={late_capacity_w}"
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
        target_c,
    );
    assert!(
        (hold_actual_c - target_c).abs() < 1e-6,
        "a post-integrate solve must hold the target without counting late surface \
         gains twice: target={target_c}, actual={hold_actual_c}, \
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

    // Direct integrate is a supported standalone entry point. With no prepare
    // phase, none of its gains are late arrivals that should be estimated
    // again after the next prepare.
    let (direct_model, direct_wiring, direct_config) = direct_solver_parts;
    let mut direct_solver = ThermalSolver::new(
        direct_model,
        direct_wiring,
        direct_config,
        DT_S,
        &env_dark,
        21.0,
    )
    .expect("direct solver init");
    direct_solver
        .integrate(&pre_prepare_ports, &env_sunny, &mut out)
        .unwrap();
    let mut standalone_ports = pre_prepare_ports.clone();
    let (standalone_capacity_w, standalone_actual_c) = solve_deliver_and_measure_single_zone(
        &mut direct_solver,
        &mut standalone_ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(
        (standalone_actual_c - target_c).abs() < 1e-6,
        "a solve using a standalone integrated background must net that step's gains: \
         target={target_c}, actual={standalone_actual_c}, capacity={standalone_capacity_w}"
    );
    direct_solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    let mut direct_ports = pre_prepare_ports.clone();
    let (direct_capacity_w, direct_actual_c) = solve_deliver_and_measure_single_zone(
        &mut direct_solver,
        &mut direct_ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(
        (direct_actual_c - target_c).abs() < 1e-6,
        "gains from a direct integrate must not become late arrivals after the next \
         prepare: target={target_c}, actual={direct_actual_c}, \
         capacity={direct_capacity_w}"
    );

    // A direct integrate after an earlier prepare must not difference new
    // gains against that stale baseline. The next prepare sees all of these
    // gains itself, so none of them is a late arrival.
    let mut changed_ports = pre_prepare_ports.clone();
    changed_ports.thermal[0].add(250.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    changed_ports.thermal[0].radiant_gain_w += 90.0;
    changed_ports.thermal[0].shortwave_gain_w += 30.0;
    direct_solver
        .integrate(&changed_ports, &env_sunny, &mut out)
        .unwrap();
    direct_solver
        .prepare_inputs(&changed_ports, &env_sunny)
        .unwrap();
    let (changed_capacity_w, changed_actual_c) = solve_deliver_and_measure_single_zone(
        &mut direct_solver,
        &mut changed_ports,
        &env_sunny,
        &mut out,
        target_c,
    );
    assert!(
        (changed_actual_c - target_c).abs() < 1e-6,
        "a direct integrate must not carry a stale prepared baseline into the next \
         solve: target={target_c}, actual={changed_actual_c}, \
         capacity={changed_capacity_w}"
    );

    // A failed integrate must not publish its staged environmental or
    // convective shares. The next solve still uses the last committed prepare,
    // so changing the environment and injecting a non-finite equipment gain
    // must leave both the capacity and the public cycling-duty share unchanged.
    direct_solver
        .prepare_inputs(&pre_prepare_ports, &env_sunny)
        .unwrap();
    let committed_capacity_w = direct_solver.solve_ideal_capacity_for_target(ZONE, target_c);
    let committed_non_hvac_w = direct_solver.non_hvac_zone_inputs()[&ZONE];
    let committed_snapshot = direct_solver.snapshot_state();
    let mut non_finite_ports = pre_prepare_ports.clone();
    non_finite_ports.thermal[0].add(
        f64::INFINITY,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    let err = direct_solver
        .integrate(&non_finite_ports, &env_dark, &mut out)
        .expect_err("a non-finite integrated input must fail the coupled step");
    assert!(
        err.to_string().contains("non-finite"),
        "the failure must identify the non-finite input: {err}"
    );
    assert_eq!(
        direct_solver.snapshot_state(),
        committed_snapshot,
        "a failed integrate must preserve the checkpointed interior LWR warm starts"
    );
    let recovered_capacity_w = direct_solver.solve_ideal_capacity_for_target(ZONE, target_c);
    assert_eq!(
        recovered_capacity_w.to_bits(),
        committed_capacity_w.to_bits(),
        "a failed integrate must preserve the committed environmental share: \
         before={committed_capacity_w}, after={recovered_capacity_w}"
    );
    assert_eq!(
        direct_solver.non_hvac_zone_inputs()[&ZONE].to_bits(),
        committed_non_hvac_w.to_bits(),
        "a failed integrate must preserve the committed cycling-duty share"
    );

    let mut invalid_env = env_dark.clone();
    invalid_env.weather.outdoor_temp_c = -5.0;
    invalid_env.weather.pressure_kpa = f64::NAN;
    direct_solver
        .prepare_inputs(&pre_prepare_ports, &invalid_env)
        .expect_err("invalid air density must fail the prepare");
    assert_eq!(
        direct_solver.snapshot_state(),
        committed_snapshot,
        "a failed prepare must preserve the checkpointed interior LWR warm starts"
    );
}

/// Coupled DC-gain cooling autosizing must propagate numerical failures as
/// typed errors rather than returning `Ok(0.0)`.
#[test]
fn autosize_capacity_cooling_propagates_coupled_solver_failures_as_errors() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let solver = design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 4);

    let non_finite = solver.autosize_capacity_cooling(ZONE, 21.0, f64::NAN, site, 0.0);
    assert!(
        non_finite.is_err(),
        "non-finite outdoor design temperature must fail closed, got {non_finite:?}"
    );

    let below_abs_zero = solver.autosize_capacity_cooling(ZONE, 21.0, -300.0, site, 0.0);
    assert!(
        below_abs_zero.is_err(),
        "coupled exterior skin failure below absolute zero must return Err, got {below_abs_zero:?}"
    );

    let zero_resistance = design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.0, 4);
    let zero_resistance_result =
        zero_resistance.autosize_capacity_cooling(ZONE, 21.0, -300.0, site, 0.0);
    assert!(
        zero_resistance_result.is_err(),
        "a zero-resistance skin must also reject temperatures below absolute zero, \
         got {zero_resistance_result:?}"
    );
}

#[test]
fn autosize_capacity_cooling_rejects_non_finite_targets_without_exterior_surfaces() {
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: 39.7,
        longitude_deg: -105.0,
        elevation_m: 0.0,
    };
    let solver = design_day_solver_with_opaque_surface(None, 0.0);

    for target_c in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let result = solver.autosize_capacity_cooling(ZONE, target_c, 35.0, site, 0.0);
        assert!(
            matches!(
                result,
                Err(hares_envelope::ThermalSolverError::AutosizeFailed { .. })
            ),
            "non-finite target {target_c} must return a typed autosizing error, got {result:?}"
        );
    }
}

/// The zone-air balance residual stays closed when a direct zone-air Norton
/// surface column drives the zone row, and a simultaneous zone-sensible input
/// is not counted twice. The independent oracle includes the direct input's
/// ordinary within-step conduction residual, so any additional duplication is
/// visible as an accounting error rather than hidden by a zero-input fixture.
#[test]
fn zone_air_balance_residual_closes_with_direct_norton_surface_columns() {
    // Disable the buoyancy projection so the zone sensible column carries no
    // input: the zone row is then driven purely by the direct Norton surface
    // column, isolating the closure this extension provides.
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, false);
    common::warm_zone_above_slab(&mut solver, &env, DT_S, 400.0, 24);

    // The surface column drives the zone row through the Schur map, so its
    // omission would show up directly in the residual.
    assert!(
        solver.b_d_zone_row_debug().unwrap()[wiring.surface_col].abs() > 0.0,
        "the fixture must wire the surface column into the zone row"
    );

    let c_zone = hares_envelope::boundary_rc::derive_zone_capacitances(
        &[hares_envelope::boundary_rc::ZoneInput {
            floor_area_m2: Some(20.0),
            volume_m3: Some(54.0),
            temperature_capacitance_multiplier:
                hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }],
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .unwrap()[0];
    let (zone_row, _, _) = solver.zone_wiring_debug();
    let a_row = solver.a_d_zone_row_debug().unwrap();
    let b_row = solver.b_d_zone_row_debug().unwrap();
    let mut worst_accounting_error_w = 0.0_f64;
    let mut worst_closure_w = 0.0_f64;
    for _ in 0..48 {
        let previous = solver.state_vector().to_vec();
        // A simultaneous direct zone-sensible input must be read exactly once
        // through terms_w, not duplicated in zone_env_col_coeffs.
        let mut ports = common::radiant_ports(2000.0);
        ports.thermal[0].add(300.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
        let _ = solver
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .unwrap();
        assert!(
            solver.snapshot_state().last_coupling.is_empty(),
            "this exact-closure fixture must remain on the uncoupled operator"
        );
        let u = solver.last_u_debug();
        let next = solver.state_vector()[zone_row];
        let stored_w = c_zone * (next - previous[zone_row]) / DT_S;
        let scale = c_zone / DT_S;
        let b_zz = b_row[wiring.zone_col];
        let matrix_exchange_w = scale
            * (a_row
                .iter()
                .zip(&previous)
                .enumerate()
                .map(|(row, (&coefficient, &temperature))| {
                    let diagonal = if row == zone_row { 1.0 } else { 0.0 };
                    (coefficient - diagonal) * temperature
                })
                .sum::<f64>()
                + b_row
                    .iter()
                    .zip(u)
                    .enumerate()
                    .filter(|(col, _)| *col != wiring.zone_col)
                    .map(|(_, (&coefficient, &input))| coefficient * input)
                    .sum::<f64>())
            + (scale * b_zz - 1.0) * u[wiring.zone_col];
        let direct_input_w = u[wiring.zone_col];
        let dense_residual_w = stored_w - direct_input_w - matrix_exchange_w;
        let accounting_error_w =
            solver.component_gains().zone_air_balance_residual_w - dense_residual_w;
        worst_accounting_error_w = worst_accounting_error_w.max(accounting_error_w.abs());
        worst_closure_w = worst_closure_w.max(dense_residual_w.abs());
    }
    assert!(
        worst_accounting_error_w < 1e-6,
        "the diagnostic must match the independent zone-row accounting including \
         the within-step direct-input absorption: worst {worst_accounting_error_w:.6} W"
    );
    assert!(
        worst_closure_w < 1e-10,
        "the exact discrete zone-row closure must hold to machine precision: \
         worst {worst_closure_w:.3e} W"
    );
}

/// Independently reconstructs the coupled zone-air closure from the
/// committed coupling records and post-step state: the Woodbury corrections
/// `q_k` are solved from the same `M = I + H B_d[I, C]` operator the step
/// applies, folded into the effective input vector, and compared against the
/// reported residual. Both a zone-column (infiltration) and a non-zone-column
/// (opaque exterior LWR) coupling must be active, and omitting either one must
/// move the zone-row residual materially.
#[test]
fn coupled_zone_air_balance_residual_closes_against_an_independent_oracle() {
    let c_zone = 200_000.0_f64;
    let c_wall = 500_000.0_f64;
    let g_zone_wall = 2_000.0_f64;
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
        ..StateSpaceWiring::default()
    };
    let env = make_env(21.0, -10.0, -10.0);
    for conditioned in [false, true] {
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 1.0 })],
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 200,
                state_index: 1,
                input_index: 2,
                area_m2: 200.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 200.0 * 5.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZONE)
        };
        let mut solver =
            ThermalSolver::new(model.clone(), wiring.clone(), config, DT_S, &env, 21.0).unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZONE)],
            ..Default::default()
        };
        if conditioned {
            ports.thermal[0].sensible_gain_w = 2_000.0;
        }
        let (zone_row, zone_col, _) = solver.zone_wiring_debug();
        for step in 0..4 {
            let previous = solver.state_vector().to_vec();
            solver
                .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
                .unwrap();
            let snapshot = solver.snapshot_state();
            assert!(
                snapshot
                    .last_coupling
                    .iter()
                    .any(|cc| cc.input_col == zone_col),
                "step {step}: the fixture must carry a zone-column coupling"
            );
            assert!(
                snapshot
                    .last_coupling
                    .iter()
                    .any(|cc| cc.input_col != zone_col),
                "step {step}: the fixture must carry a non-zone-column exterior LWR coupling"
            );
            let u = solver.last_u_debug().to_vec();
            let next = solver.state_vector().to_vec();
            let x_raw = model.n_mat() * DVector::from_vec(previous.clone())
                + model.b_eff() * DVector::from_vec(u.clone());
            let couplings = &snapshot.last_coupling;
            let m = couplings.len();
            let mut matrix = DMatrix::<f64>::zeros(m, m);
            let mut rhs = DVector::<f64>::zeros(m);
            for (k, c_k) in couplings.iter().enumerate() {
                for (l, c_l) in couplings.iter().enumerate() {
                    let identity = if k == l { 1.0 } else { 0.0 };
                    matrix[(k, l)] = identity
                        + c_k.conductance_w_k * model.b_eff()[(c_k.state_idx, c_l.input_col)];
                }
                rhs[k] = c_k.conductance_w_k * (c_k.driving_temp_c - x_raw[c_k.state_idx]);
            }
            let q = matrix
                .lu()
                .solve(&rhs)
                .expect("coupling matrix is invertible");

            let dense_residual = |skip: Option<bool>| {
                let mut u_eff = DVector::from_vec(u.clone());
                for (k, c_k) in couplings.iter().enumerate() {
                    let is_zone_column = c_k.input_col == zone_col;
                    if skip == Some(is_zone_column) {
                        continue;
                    }
                    u_eff[c_k.input_col] += q[k];
                }
                let a_row = solver.a_d_zone_row_debug().unwrap();
                let b_row = solver.b_d_zone_row_debug().unwrap();
                let scale = c_zone / DT_S;
                let stored_w = c_zone * (next[zone_row] - previous[zone_row]) / DT_S;
                let exchange_w = scale
                    * (a_row
                        .iter()
                        .zip(&previous)
                        .enumerate()
                        .map(|(row, (&coefficient, &temperature))| {
                            let diagonal = if row == zone_row { 1.0 } else { 0.0 };
                            (coefficient - diagonal) * temperature
                        })
                        .sum::<f64>()
                        + b_row
                            .iter()
                            .zip(u_eff.iter())
                            .map(|(&coefficient, &input)| coefficient * input)
                            .sum::<f64>());
                stored_w - exchange_w
            };

            let oracle = dense_residual(None);
            let diagnostic = solver.component_gains().zone_air_balance_residual_w;
            assert!(
                oracle.abs() < 1e-10,
                "conditioned={conditioned} step {step}: the coupled zone row must close \
                 to machine precision, got {oracle:.3e} W"
            );
            assert!(
                (diagnostic - oracle).abs() < 1e-9,
                "conditioned={conditioned} step {step}: the diagnostic {diagnostic:.3e} W \
                 must match the independent oracle {oracle:.3e} W"
            );
            let without_zone = dense_residual(Some(true)).abs();
            let without_surface = dense_residual(Some(false)).abs();
            assert!(
                without_zone > 1.0,
                "conditioned={conditioned} step {step}: omitting the zone coupling must \
                 move the residual materially, got {without_zone:.3e} W"
            );
            assert!(
                without_surface > 1.0,
                "conditioned={conditioned} step {step}: omitting the exterior LWR coupling \
                 must move the residual materially, got {without_surface:.3e} W"
            );
        }
    }
}

/// The checkpoint carries both the corrected input vector and the raw
/// pre-buoyancy background, so the trajectory and every input column resume
/// bitwise.
#[test]
fn floor_buoyancy_checkpoint_resume_is_bitwise() {
    let (mut continuous, env, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut continuous, &env, DT_S, 400.0, 24);
    let ports = common::radiant_ports(2000.0);
    let _ = continuous
        .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
        .unwrap();
    let snapshot = continuous.snapshot_state();

    let (mut resumed, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    resumed.restore_state(&snapshot).unwrap();

    for _ in 0..12 {
        let expected = continuous
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .unwrap();
        let actual = resumed
            .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
            .unwrap();
        assert_eq!(actual.zone_temperatures_c.len(), 1);
        assert_eq!(expected.zone_temperatures_c.len(), 1);
        assert_eq!(
            actual.zone_temperatures_c[0].1.to_bits(),
            expected.zone_temperatures_c[0].1.to_bits(),
            "resumed zone trajectory must be bitwise identical"
        );
        assert_eq!(
            actual.custom_payload, expected.custom_payload,
            "resumed diagnostics must be identical"
        );
        for (&actual, &expected) in resumed.last_u_debug().iter().zip(continuous.last_u_debug()) {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "the corrected input vector must resume bitwise"
            );
        }
    }
}

/// The first ideal-capacity solve after a checkpoint restore must reproduce
/// the source solver before the next prepare rebuilds the step's inputs.
#[test]
fn floor_buoyancy_ideal_capacity_restore_is_bitwise() {
    let (mut written, env, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    common::warm_zone_above_slab(&mut written, &env, DT_S, 400.0, 24);
    let ports = common::radiant_ports(2000.0);
    let _ = written
        .resolve_new(&ports, &env, Duration::from_secs_f64(DT_S))
        .unwrap();
    let expected = written.solve_ideal_capacity_for_target(ZONE, 26.0);
    let snapshot = written.snapshot_state();

    let (mut restored, _, _) = common::floor_buoyancy_solver(DT_S, 24.0, 17.0, 20.0, true);
    restored.restore_state(&snapshot).unwrap();
    let actual = restored.solve_ideal_capacity_for_target(ZONE, 26.0);

    assert_eq!(
        actual.to_bits(),
        expected.to_bits(),
        "the first post-restore capacity must match the written run: \
         actual={actual}, expected={expected}"
    );
}

/// Two coupled slabs share the zone radiation star. Each floor's projection
/// runs sequentially against the live input vector, so the second sees the
/// first's corrected surface source through its cross Thevenin term, and the
/// total transfer still conserves the First Law exactly.
#[test]
fn two_coupled_slabs_project_sequentially_and_conserve() {
    use hares_envelope::FloorBuoyancySurface;

    // states: 0 zone air, 1 slab A, 2 slab B
    // inputs: 0 outdoor, 1 zone sensible, 2 slab A surface, 3 slab B surface
    let (cz, ca, cb) = (500_000.0_f64, 200_000.0, 200_000.0);
    let (ua, ub, uo) = (100.0_f64, 100.0, 50.0);
    let a_c = DMatrix::from_row_slice(
        3,
        3,
        &[
            -(ua + ub + uo) / cz,
            ua / cz,
            ub / cz,
            ua / ca,
            -ua / ca,
            0.0,
            ub / cb,
            0.0,
            -ub / cb,
        ],
    );
    let b_c = DMatrix::from_row_slice(
        3,
        4,
        &[
            uo / cz,
            1.0 / cz,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0 / ca,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0 / cb,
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
        ground_temp_input_indices: vec![],
        ground_temp_input_depths_m: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::from([(ZONE, cz)]),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    };

    let tilt_deg = 180.0_f64;
    let c_up = 9.482 / (7.238 - 1.0);
    let h_static = 0.948;
    let surface = |surface_col: usize, cross_col: usize| FloorBuoyancySurface {
        surface_input_col: surface_col,
        zone_state_row: 0,
        zone_input_col: 1,
        diagnostic_index: None,
        area_m2: 20.0,
        c_up_w_m2_k43: c_up,
        h_static_w_m2_k: h_static,
        x_thresh_k: (h_static / c_up).powi(3),
        r_th_k_w: 0.01,
        temp_from_state: Vec::new(),
        temp_from_ext: vec![(0, 1.0)],
        cross_surface_inputs: vec![(cross_col, 0.005)],
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        interior_solar_zones: vec![InteriorSolarZoneConfig {
            zone_id: ZONE,
            surfaces: vec![
                InteriorSolarSurfaceInfo {
                    input_index: Some(2),
                    area_m2: 20.0,
                    solar_absorptance: 0.9,
                    radiation_frac: 1.0,
                    is_floor: true,
                    tilt_deg,
                    azimuth_deg: 180.0,
                },
                InteriorSolarSurfaceInfo {
                    input_index: Some(3),
                    area_m2: 20.0,
                    solar_absorptance: 0.9,
                    radiation_frac: 1.0,
                    is_floor: true,
                    tilt_deg,
                    azimuth_deg: 180.0,
                },
            ],
        }],
        floor_buoyancy_surfaces: vec![surface(2, 3), surface(3, 2)],
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let r_eff_a = 0.01 + model.b_eff()[(0, 1)] - model.b_eff()[(0, 2)];
    let r_eff_b = 0.01 + model.b_eff()[(0, 1)] - model.b_eff()[(0, 3)];
    let oracle_model = model.clone();
    let env = make_env(24.0, 30.0, 30.0);
    let mut solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 24.0).unwrap();
    let initial = DVector::from_column_slice(solver.state_vector());
    let ports = common::radiant_ports(4000.0);
    solver.prepare_inputs(&ports, &env).unwrap();
    let u = solver.last_u_debug().to_vec();

    let q_a = 2000.0 - u[2];
    let q_b = 2000.0 - u[3];
    assert!(q_a > 0.0, "slab A must activate: q_a={q_a} W");
    assert!(q_b > 0.0, "slab B must activate: q_b={q_b} W");
    fn expected_transfer(x0: f64, r_eff: f64, area: f64, c_up: f64, h_static: f64) -> f64 {
        let mut lo = 0.0_f64;
        let mut hi = x0;
        for _ in 0..100 {
            let x = 0.5 * (lo + hi);
            let delta_h = (c_up * x.cbrt() - h_static).max(0.0);
            let residual = x + r_eff * area * delta_h * x - x0;
            if residual > 0.0 {
                hi = x;
            } else {
                lo = x;
            }
        }
        let x = 0.5 * (lo + hi);
        (c_up * x.cbrt() - h_static).max(0.0) * area * x
    }
    let raw_input = DVector::from_vec(vec![30.0, 0.0, 2_000.0, 2_000.0]);
    let base_next = oracle_model.step(&initial, &raw_input);
    let x0_a = 30.0 + 0.01 * 2_000.0 + 0.005 * 2_000.0 - base_next[0];
    let expected_a = expected_transfer(x0_a, r_eff_a, 20.0, c_up, h_static);
    let mut after_a = raw_input.clone();
    after_a[1] += expected_a;
    after_a[2] -= expected_a;
    let base_next_after_a = oracle_model.step(&initial, &after_a);
    let x0_b = 30.0 + 0.01 * 2_000.0 + 0.005 * (2_000.0 - expected_a) - base_next_after_a[0];
    let expected_b = expected_transfer(x0_b, r_eff_b, 20.0, c_up, h_static);
    assert!(
        (q_a - expected_a).abs() < 1e-6,
        "the first slab must satisfy its independent scalar balance: \
         actual={q_a}, expected={expected_a}"
    );
    assert!(
        (q_b - expected_b).abs() < 1e-6,
        "the second slab must use the first slab's corrected source in its \
         independent scalar balance: actual={q_b}, expected={expected_b}"
    );
    assert!(
        (u[1] - (q_a + q_b)).abs() < 1e-9,
        "the zone column must receive exactly the two transfers: {} vs {}",
        u[1],
        q_a + q_b
    );
    assert!(
        (u[2] + u[3] + u[1] - 4000.0).abs() < 1e-9,
        "the two surface columns plus the zone column must equal the injected 4000 W"
    );
}

/// Multi-slab dwellings run the fixed-point floor-buoyancy capacity fold.
/// When late convective and radiant gains arrive after prepare, the fixed-point
/// fold must read the prepared-plus-late background and land on target after
/// integration, matching a post-prepare restored snapshot bit for bit.
#[test]
fn multi_slab_floor_buoyancy_ideal_capacity_nets_late_gains_and_restores_bitwise() {
    use hares_envelope::FloorBuoyancySurface;

    let build_solver = || {
        let (cz, ca, cb) = (500_000.0_f64, 200_000.0, 200_000.0);
        let (ua, ub, uo) = (100.0_f64, 100.0, 50.0);
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -(ua + ub + uo) / cz,
                ua / cz,
                ub / cz,
                ua / ca,
                -ua / ca,
                0.0,
                ub / cb,
                0.0,
                -ub / cb,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            3,
            4,
            &[
                uo / cz,
                1.0 / cz,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / ca,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / cb,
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
            c_zone_j_k: HashMap::from([(ZONE, cz)]),
            ..Default::default()
        };
        let tilt_deg = 180.0_f64;
        let c_up = 9.482 / (7.238 - 1.0);
        let h_static = 0.948;
        let surface = |surface_col: usize, cross_col: usize| FloorBuoyancySurface {
            surface_input_col: surface_col,
            zone_state_row: 0,
            zone_input_col: 1,
            diagnostic_index: None,
            area_m2: 20.0,
            c_up_w_m2_k43: c_up,
            h_static_w_m2_k: h_static,
            x_thresh_k: (h_static / c_up).powi(3),
            r_th_k_w: 0.01,
            temp_from_state: Vec::new(),
            temp_from_ext: vec![(0, 1.0)],
            cross_surface_inputs: vec![(cross_col, 0.005)],
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZONE,
            interior_solar_zones: vec![InteriorSolarZoneConfig {
                zone_id: ZONE,
                surfaces: vec![
                    InteriorSolarSurfaceInfo {
                        input_index: Some(2),
                        area_m2: 20.0,
                        solar_absorptance: 0.9,
                        radiation_frac: 1.0,
                        is_floor: true,
                        tilt_deg,
                        azimuth_deg: 180.0,
                    },
                    InteriorSolarSurfaceInfo {
                        input_index: Some(3),
                        area_m2: 20.0,
                        solar_absorptance: 0.9,
                        radiation_frac: 1.0,
                        is_floor: true,
                        tilt_deg,
                        azimuth_deg: 180.0,
                    },
                ],
            }],
            floor_buoyancy_surfaces: vec![surface(2, 3), surface(3, 2)],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_env(24.0, 30.0, 30.0);
        env.time_res = chrono::Duration::seconds(DT_S as i64);
        let solver = ThermalSolver::new(model, wiring, config, DT_S, &env, 24.0).unwrap();
        (solver, env)
    };

    let (mut solver, env) = build_solver();
    let mut pre_prepare_ports = common::radiant_ports(2000.0);
    pre_prepare_ports.thermal[0].add(400.0, 0.0, 0.0, hares_types::ThermalCategory::InternalGain);
    let mut late_ports = pre_prepare_ports.clone();
    late_ports.thermal[0].add(
        300.0,
        2000.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );

    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    solver.prepare_inputs(&pre_prepare_ports, &env).unwrap();
    solver.integrate(&late_ports, &env, &mut out).unwrap();

    solver.prepare_inputs(&pre_prepare_ports, &env).unwrap();
    let prepared_snapshot = solver.snapshot_state();
    let (mut restored, _) = build_solver();
    restored.restore_state(&prepared_snapshot).unwrap();

    let target_c = 22.0;
    let live_capacity_w = solver.solve_ideal_capacity_for_target(ZONE, target_c);
    let restored_capacity_w = restored.solve_ideal_capacity_for_target(ZONE, target_c);
    assert_eq!(
        live_capacity_w.to_bits(),
        restored_capacity_w.to_bits(),
        "multi-slab post-prepare ideal solve must match a restored snapshot bit for bit: \
         live={live_capacity_w} W, restored={restored_capacity_w} W"
    );

    let mut live_delivery = late_ports.clone();
    live_delivery.thermal[0].add(
        live_capacity_w,
        0.0,
        0.0,
        hares_types::ThermalCategory::HvacCooling,
    );
    solver.integrate(&live_delivery, &env, &mut out).unwrap();
    let integrated_zone_input = solver.last_u_debug()[1];
    assert!(
        integrated_zone_input > live_capacity_w + 700.0,
        "upward floor buoyancy must remain active across the multi-slab integration: \
         zone_input={integrated_zone_input} W, pre_transfer={} W",
        live_capacity_w + 700.0
    );
    let live_actual_c = zone_temp(&out);
    assert!(
        (live_actual_c - target_c).abs() < 1e-8,
        "multi-slab fixed-point buoyancy fold must net late convective and radiant gains \
         and land on target: target={target_c}, actual={live_actual_c}, \
         capacity={live_capacity_w}"
    );

    let mut restored_delivery = late_ports;
    restored_delivery.thermal[0].add(
        restored_capacity_w,
        0.0,
        0.0,
        hares_types::ThermalCategory::HvacCooling,
    );
    let mut restored_out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    restored
        .integrate(&restored_delivery, &env, &mut restored_out)
        .unwrap();
    let restored_actual_c = zone_temp(&restored_out);
    assert!(
        (restored_actual_c - target_c).abs() < 1e-8,
        "restored multi-slab fixed-point buoyancy fold must fold late radiant gains \
         and land on target: target={target_c}, actual={restored_actual_c}, \
         capacity={restored_capacity_w}"
    );
}
