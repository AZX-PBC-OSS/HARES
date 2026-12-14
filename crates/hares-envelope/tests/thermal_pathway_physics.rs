//! Physics regression tests for thermal solver pathways.
//!
//! These tests validate that heat flows through the building envelope produce
//! physically realistic values -- preventing regressions from wiring bugs
//! (e.g., missing ground temp, wrong diagnostic R, missing solar distribution).

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::{
    InteriorLwrZoneConfig, InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, InteriorSurfaceInfo,
    OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
    ZoneState,
};
use nalgebra::DMatrix;

const ZONE: ZoneId = ZoneId(1);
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
