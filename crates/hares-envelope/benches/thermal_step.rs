//! Microbenchmark for the ThermalSolver per-step hot path - the standing
//! gate for the solver-step performance rule ("zero per-step cost, or a
//! benches/ before/after number").
//!
//! Four groups:
//!
//! * `thermal_step`: the single-call `resolve` entry point.
//! * `prepare_solve_integrate`: the split two-phase sequence
//!   (`prepare_inputs` then `integrate`) around the dispatch boundary.
//! * `window_distribution`: the multi-window solar pass, where each window
//!   of a zone reuses the zone's once-per-step stamped beam weights.
//! * `scheduled_variant`: a scheduled-flow step whose variants are baked at
//!   nominal density, so runtime steps carry a signed residual coupling and
//!   switch variants across a multi-rate schedule.
//!
//! Covers the orchestration the raw `rc_solver` bench does not:
//! `build_input_vector` (slot-map irradiance lookup, solar distribution,
//! iterative exterior LWR with warm start, window sky correction),
//! infiltration coupling, and the coupled state advance.
//!
//! Standing record, the environment-half reuse's paired gate (measured
//! 2026-11-05, five rounds, one sitting, base and tip alternating, the
//! identical binary re-run per side as the base-versus-base noise
//! control): the two-phase step sequence improves 11.1 to 17.5 percent per
//! matched pair (median of medians 12.3 percent: 720.47 ns to 631.83 ns)
//! against a base-vs-base noise span of 8.9 percent, every pair outside
//! it. The end-to-end `rl_step` benches read shifts of +3.2 (single),
//! +2.3 (vec 10) and +18.5 (vec 100) percent, each inside its own
//! base-vs-base span (30.7, 6.7, 53.8 percent) with matched-pair signs
//! flipping, so no regression is supported there. The allocation census's
//! zero-allocation witnesses pass at both sides (0 = 0 per side).
//!
//! The `thermal_step` and `prepare_solve_integrate` fixtures share the
//! topology: one conditioned zone, 4 opaque exterior surfaces (roof +
//! 3 walls, iterative rad_frac > 0 path), 1 south window (U-factor
//! correction path), 1 slab to ground (linearized path), AIM-2-style
//! infiltration coupling. 15-minute timestep. The `window_distribution` fixture
//! is one zone with four cardinal windows and four interior solar surfaces.

use std::collections::HashMap;
use std::hint::black_box;
use std::time::Duration;

use chrono::TimeZone;
use criterion::{Criterion, criterion_group, criterion_main};
use hares_envelope::VentilationFlowModel;
use hares_envelope::thermal_solver::{
    BoundaryCategory, DoorwayConfig, DoorwayOpenFraction, ExteriorSurfaceInfo,
    IdealCapacityRequest, InfiltrationMethod, InteriorSolarSurfaceInfo, InteriorSolarZoneConfig,
    MechanicalVentilationParams, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
    WindowSolarProperties,
};
use hares_envelope::{OutputMapping, StateSpaceModel};
use hares_physics::solar::GlazingCurve;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    DomainSolver, DomainUpdate, EnvironmentState, GridState, PortSlots, SurfaceIrradiance,
    ThermalAccumulator, WeatherState, ZoneId, ZoneState,
};
use nalgebra::DMatrix;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const ZONE: ZoneId = ZoneId(1);

/// The shared summer-afternoon environment with the caller's irradiance
/// entries substituted, so the step fixtures differ only in their surfaces.
fn env_with_irradiance(irradiance: Vec<SurfaceIrradiance>) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: 24.0,
            humidity_ratio: 0.010,
            volume_m3: 300.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 33.0,
            outdoor_humidity_ratio: 0.012,
            wind_speed_m_s: 3.5,
            wind_dir_deg: 220.0,
            ground_temp_c: 18.0,
            sky_temp_c: 12.0,
            pressure_kpa: 101.325,
            solar_irradiance: irradiance,
            outdoor_wet_bulb_c: 22.0,
            outdoor_enthalpy_j_kg: 60_000.0,
            ghi_w_m2: 900.0,
            dni_w_m2: 700.0,
            dhi_w_m2: 150.0,
            solar_altitude_deg: 55.0,
            solar_azimuth_deg: 250.0,
            mains_temp_c: 18.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 12.0,
            ground_phase_day: 35.0,
            day_of_year: 200.0,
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
        equipment_telemetry: HashMap::new(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: denver_offset::denver_offset()
            .with_ymd_and_hms(2026, 7, 19, 14, 0, 0)
            .single()
            .expect("valid time"),
        time_res: chrono::Duration::seconds(900),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

/// The opaque/window/slab fixture's environment: one roof, three wall and
/// one window irradiance entry.
fn bench_env() -> EnvironmentState {
    env_with_irradiance(vec![
        SurfaceIrradiance {
            surface_id: 10, // roof, horizontal
            direct_w_m2: 850.0,
            diffuse_w_m2: 120.0,
            reflected_w_m2: 30.0,
            angle_of_incidence_rad: 0.4,
        },
        SurfaceIrradiance {
            surface_id: 11, // south wall
            direct_w_m2: 300.0,
            diffuse_w_m2: 110.0,
            reflected_w_m2: 60.0,
            angle_of_incidence_rad: 0.9,
        },
        SurfaceIrradiance {
            surface_id: 12, // east wall
            direct_w_m2: 180.0,
            diffuse_w_m2: 110.0,
            reflected_w_m2: 55.0,
            angle_of_incidence_rad: 1.2,
        },
        SurfaceIrradiance {
            surface_id: 13, // west wall
            direct_w_m2: 620.0,
            diffuse_w_m2: 110.0,
            reflected_w_m2: 55.0,
            angle_of_incidence_rad: 0.7,
        },
        SurfaceIrradiance {
            surface_id: 20, // south window
            direct_w_m2: 300.0,
            diffuse_w_m2: 110.0,
            reflected_w_m2: 60.0,
            angle_of_incidence_rad: 0.9,
        },
    ])
}

/// The four-window fixture's environment: one entry per cardinal window.
fn window_env() -> EnvironmentState {
    env_with_irradiance(vec![
        SurfaceIrradiance {
            surface_id: 20, // north window
            direct_w_m2: 120.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 1.1,
        },
        SurfaceIrradiance {
            surface_id: 21, // east window
            direct_w_m2: 520.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 45.0,
            angle_of_incidence_rad: 0.8,
        },
        SurfaceIrradiance {
            surface_id: 22, // south window
            direct_w_m2: 760.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 55.0,
            angle_of_incidence_rad: 0.5,
        },
        SurfaceIrradiance {
            surface_id: 23, // west window
            direct_w_m2: 260.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 45.0,
            angle_of_incidence_rad: 1.0,
        },
    ])
}

fn bench_solver(env: &EnvironmentState) -> ThermalSolver {
    bench_solver_with_infiltration(env, Vec::new())
}

fn airflow_solver(env: &EnvironmentState) -> ThermalSolver {
    bench_solver_with_infiltration(env, vec![(ZONE, InfiltrationMethod::Ach { ach: 0.5 })])
}

/// The slab's LWR coupling keeps `last_coupling` non-empty even without
/// infiltration, so the airflow benchmarks must identify the zone column
/// explicitly rather than merely checking that any coupling exists.
fn assert_airflow_coupling(solver: &ThermalSolver) {
    let state_idx = solver.wiring().zone_state_indices[&ZONE];
    let input_col = solver.wiring().zone_sensible_input_indices[&ZONE];
    assert!(
        solver
            .snapshot_state()
            .last_coupling
            .iter()
            .any(|coupling| {
                coupling.state_idx == state_idx
                    && coupling.input_col == input_col
                    && coupling.conductance_w_k > 0.0
            }),
        "the benchmark must carry the nonzero infiltration coupling, not only slab LWR"
    );
}

fn bench_solver_with_infiltration(
    env: &EnvironmentState,
    infiltration: Vec<(ZoneId, InfiltrationMethod)>,
) -> ThermalSolver {
    // States: 0=zone air, 1..=4 = outer nodes of roof/walls, 5 = slab node.
    // Inputs: 0=outdoor, 1=ground, 2..=5 ext-surface injections,
    // 6=interior-surface (unused placeholder), 7=zone sensible.
    let n_states = 6;
    let n_inputs = 8;
    let c_zone = 360_000.0; // J/K
    let c_node = 900_000.0;

    let mut a_c = DMatrix::zeros(n_states, n_states);
    let mut b_c = DMatrix::zeros(n_states, n_inputs);
    // Zone ↔ outdoor (window UA + infiltration-free fabric) and zone ↔ surfaces.
    a_c[(0, 0)] = -(5.0 + 4.0 * 3.0) / c_zone;
    b_c[(0, 0)] = 5.0 / c_zone;
    for i in 1..=4 {
        a_c[(i, i)] = -(3.0 + 3.0) / c_node;
        a_c[(i, 0)] = 3.0 / c_node;
        a_c[(0, i)] = 3.0 / c_zone;
        a_c[(0, 0)] -= 3.0 / c_zone;
        b_c[(i, 0)] = 3.0 / c_node;
        b_c[(i, 1 + i)] = 1.0 / c_node; // ext-surface injection column
    }
    // Slab ↔ zone and slab ↔ ground.
    a_c[(5, 5)] = -(4.0 + 2.0) / (2.0 * c_node);
    a_c[(5, 0)] = 4.0 / (2.0 * c_node);
    a_c[(0, 5)] = 4.0 / c_zone;
    a_c[(0, 0)] -= 4.0 / c_zone;
    b_c[(5, 1)] = 2.0 / (2.0 * c_node);
    b_c[(0, 7)] = 1.0 / c_zone;

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 900.0, &mapping).unwrap();

    let mut surfaces = Vec::new();
    // Roof + 3 walls: iterative path (rad_frac > 0).
    for (i, (id, tilt)) in [(10_u32, 0.0), (11, 90.0), (12, 90.0), (13, 90.0)]
        .iter()
        .enumerate()
    {
        let r_film = 0.04;
        let r_half = 0.10;
        surfaces.push(ExteriorSurfaceInfo {
            surface_id: *id,
            state_index: 1 + i,
            input_index: 2 + i,
            area_m2: 40.0,
            emissivity: 0.9,
            tilt_deg: *tilt,
            azimuth_deg: 180.0,
            rad_frac: r_film / (r_film + r_half),
            rad_res_k_w: (r_film * r_half / (r_film + r_half)) / 40.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 40.0 / r_film,
            absorptance: 0.7,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 25.0,
            sky_dome_factor: 1.0,
        });
    }
    // South window: U-factor sky-correction branch.
    surfaces.push(ExteriorSurfaceInfo {
        surface_id: 20,
        state_index: 0,
        input_index: 7,
        area_m2: 8.0,
        emissivity: 0.84,
        tilt_deg: 90.0,
        azimuth_deg: 180.0,
        rad_frac: 0.0,
        rad_res_k_w: 0.0,
        local_wind_factor: 1.0,
        roughness_factor: 1.67,
        baseline_conductance_w_k: 8.0 / 0.04,
        absorptance: 0.0,
        boundary_category: Some(BoundaryCategory::Window),
        u_factor_w_m2_k: 2.5,
        h_out_w_m2_k: 25.0,
        sky_dome_factor: 1.0,
    });
    // Slab: linearized path (rad_frac == 0).
    surfaces.push(ExteriorSurfaceInfo {
        surface_id: 30,
        state_index: 5,
        input_index: 6,
        area_m2: 48.0,
        emissivity: 0.9,
        tilt_deg: 180.0,
        azimuth_deg: 180.0,
        rad_frac: 0.0,
        rad_res_k_w: 0.0,
        local_wind_factor: 1.0,
        roughness_factor: 1.67,
        baseline_conductance_w_k: 48.0 / 0.04,
        absorptance: 0.0,
        boundary_category: Some(BoundaryCategory::Floor),
        u_factor_w_m2_k: 0.0,
        h_out_w_m2_k: 25.0,
        sky_dome_factor: 1.0,
    });

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 7)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![1],
        ground_drivers: vec![hares_envelope::GroundDriver::legacy_kusuda(0.5)],
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        ..Default::default()
    };

    let config = ThermalSolverConfig {
        exterior_surfaces: surfaces,
        infiltration,
        ..ThermalSolverConfig::new(ZONE)
    };
    // The original control leaves infiltration empty; the airflow cases pass
    // the 0.5 ACH infiltration that drives the full-column Woodbury coupling.

    ThermalSolver::new(model, wiring, config, 900.0, env, 22.0).expect("bench solver")
}

/// The two-state scheduled-ventilation fixture: one zone air node and one
/// mass node, with each schedule rate folded into its discretized variant at
/// the nominal dry-air density production bakes (distinct from the runtime
/// environment's operating density). Every runtime step therefore carries a
/// signed nonzero residual coupling and switches variants when the schedule
/// rate changes. The flow schedule column is the single column in the
/// environment payload.
fn scheduled_variant_solver(env: &EnvironmentState, flow_rates_m3_s: &[f64]) -> ThermalSolver {
    let c_air = 360_000.0;
    let c_mass = 900_000.0;
    let g_film = 90.0;
    let dt = 900.0;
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
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).unwrap();
    // Production bakes the forced conductance at nominal dry-air density
    // (`solver_builder`: site pressure, annual mean ambient, zero humidity),
    // not at the runtime operating density, so the per-step residual column
    // is nonzero.
    let nominal_ambient_c = env.weather.outdoor_temp_c - 15.0;
    let density = hares_physics::air_properties::moist_air_density_kg_m3(
        env.weather.pressure_pa(),
        nominal_ambient_c,
        0.0,
    );
    let flow_models: Vec<VentilationFlowModel> = flow_rates_m3_s
        .iter()
        .map(|&flow_m3_s| {
            let g_fan = density * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
            let mut a_c_variant = a_c.clone();
            a_c_variant[(0, 0)] -= g_fan / c_air;
            let mut b_c_variant = b_c.clone();
            b_c_variant[(0, 0)] += g_fan / c_air;
            VentilationFlowModel {
                flow_m3_s,
                forced_conductance_w_k: g_fan,
                unrecovered_conductance_w_k: g_fan,
                model: StateSpaceModel::from_continuous(&a_c_variant, &b_c_variant, dt, &mapping)
                    .unwrap(),
            }
        })
        .collect();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: HashMap::from([(ZONE, c_air)]),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach: 0.0 })],
        ventilation: MechanicalVentilationParams {
            flow_schedule_col: Some(0),
            flow_models,
            // Balanced (zero recovery) makes the sensible flow the schedule
            // value itself, so the residual coupling isolates the nominal
            // versus runtime density difference.
            balanced: true,
            ..MechanicalVentilationParams::default()
        },
        ..ThermalSolverConfig::new(ZONE)
    };
    ThermalSolver::new(model, wiring, config, dt, env, 22.0).expect("scheduled variant solver")
}

/// One conditioned zone with four cardinal windows and four interior solar
/// surfaces. Every window shares the zone's per-step stamped beam weights,
/// so the window pass exercises the zone-scoped distribution the multi-window
/// optimization targets.
fn window_solver(env: &EnvironmentState) -> ThermalSolver {
    // States: 0 = zone air, 1..=4 = interior surface nodes.
    // Inputs: 0 = outdoor, 1..=4 = surface node injections,
    // 5..=8 = window solar columns, 9 = zone sensible.
    let n_states = 5;
    let n_inputs = 10;
    let c_zone = 360_000.0; // J/K
    let c_surface = 900_000.0;

    let mut a_c = DMatrix::zeros(n_states, n_states);
    let mut b_c = DMatrix::zeros(n_states, n_inputs);
    a_c[(0, 0)] = -(5.0 + 4.0 * 3.0) / c_zone;
    b_c[(0, 0)] = 5.0 / c_zone;
    for i in 1..=4 {
        a_c[(i, i)] = -3.0 / c_surface;
        a_c[(i, 0)] = 3.0 / c_surface;
        a_c[(0, i)] = 3.0 / c_zone;
        b_c[(i, i)] = 1.0 / c_surface; // surface injection column
    }
    b_c[(0, 9)] = 1.0 / c_zone; // zone sensible

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, 900.0, &mapping).unwrap();

    let window_ids = [20_u32, 21, 22, 23];
    let azimuths = [0.0, 90.0, 180.0, 270.0];
    let mut window_properties = HashMap::new();
    let mut window_zone_ids = HashMap::new();
    let mut solar_input_indices = HashMap::new();
    for (i, id) in window_ids.iter().enumerate() {
        window_properties.insert(
            *id,
            WindowSolarProperties {
                shgc: 0.45,
                winter_shgc: 0.55,
                u_factor_w_m2_k: 1.8,
                area_m2: 4.0,
                transmittance: 0.36,
                winter_transmittance: 0.42,
                radiation_frac: 0.45,
                glazing_curve: GlazingCurve::from_u_shgc(1.8, 0.45),
                tilt_deg: 90.0,
                azimuth_deg: azimuths[i],
                overhang: None,
            },
        );
        window_zone_ids.insert(*id, ZONE);
        solar_input_indices.insert(*id, 5 + i);
    }

    let interior_solar = InteriorSolarZoneConfig {
        zone_id: ZONE,
        surfaces: vec![
            InteriorSolarSurfaceInfo {
                input_index: Some(1),
                area_m2: 30.0,
                solar_absorptance: 0.6,
                radiation_frac: 0.7,
                is_floor: true,
                tilt_deg: 180.0,
                azimuth_deg: 0.0,
            },
            InteriorSolarSurfaceInfo {
                input_index: Some(2),
                area_m2: 12.0,
                solar_absorptance: 0.5,
                radiation_frac: 0.6,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 0.0,
            },
            InteriorSolarSurfaceInfo {
                input_index: Some(3),
                area_m2: 12.0,
                solar_absorptance: 0.5,
                radiation_frac: 0.6,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 90.0,
            },
            InteriorSolarSurfaceInfo {
                input_index: Some(4),
                area_m2: 12.0,
                solar_absorptance: 0.5,
                radiation_frac: 0.6,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 270.0,
            },
        ],
    };

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 9)]),
        outdoor_temp_input_indices: vec![0],
        solar_input_indices,
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        ..Default::default()
    };

    let config = ThermalSolverConfig {
        window_properties,
        window_zone_ids,
        window_ids_sorted: window_ids.to_vec(),
        interior_solar_zones: vec![interior_solar],
        ..ThermalSolverConfig::new(ZONE)
    };

    ThermalSolver::new(model, wiring, config, 900.0, env, 22.0).expect("bench solver")
}

fn thermal_step_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("thermal_step");
    group.sample_size(200);

    let env = bench_env();
    let ports = PortSlots::default();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    group.bench_function("full_step_6_surfaces_15min", |b| {
        let mut solver = bench_solver(&env);
        // Warm the exterior-surface-temperature fixed points so the measured
        // step is the steady-state hot path, not the first-call transient.
        for _ in 0..20 {
            solver
                .resolve(&ports, &env, std::time::Duration::from_secs(900), &mut out)
                .expect("warmup full resolve");
            out.clear();
        }
        b.iter(|| {
            solver
                .resolve(
                    black_box(&ports),
                    black_box(&env),
                    black_box(std::time::Duration::from_secs(900)),
                    black_box(&mut out),
                )
                .expect("full resolve");
            out.clear();
        });
    });

    group.bench_function("full_step_6_surfaces_15min_with_infiltration", |b| {
        let mut solver = airflow_solver(&env);
        for _ in 0..20 {
            solver
                .resolve(&ports, &env, std::time::Duration::from_secs(900), &mut out)
                .expect("warmup airflow resolve");
            out.clear();
        }
        assert_airflow_coupling(&solver);
        b.iter(|| {
            solver
                .resolve(
                    black_box(&ports),
                    black_box(&env),
                    black_box(std::time::Duration::from_secs(900)),
                    black_box(&mut out),
                )
                .expect("airflow resolve");
            out.clear();
        });
    });

    group.finish();
}

/// The two-phase sequence spelled out: the prepare phase's build (the
/// environment half plus the pre-dispatch ports) and the integrate phase's
/// build (the same environment half plus the post-dispatch ports) around the
/// dispatch boundary. The paired measurement for the environment-half reuse:
/// a capture that integrate adopts removes the second half's evaluation from
/// this sequence.
fn prepare_solve_integrate_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("prepare_solve_integrate");
    group.sample_size(200);

    let env = bench_env();
    let ports = PortSlots::default();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    group.bench_function("six_surfaces_15min", |b| {
        let mut solver = bench_solver(&env);
        for _ in 0..20 {
            solver.prepare_inputs(&ports, &env).expect("warmup prepare");
            solver
                .integrate(&ports, &env, &mut out)
                .expect("warmup integrate");
            out.clear();
        }
        b.iter(|| {
            solver
                .prepare_inputs(black_box(&ports), black_box(&env))
                .expect("prepare");
            solver
                .integrate(black_box(&ports), black_box(&env), black_box(&mut out))
                .expect("integrate");
            out.clear();
        });
    });

    group.bench_function("six_surfaces_with_infiltration_15min", |b| {
        let mut solver = airflow_solver(&env);
        for _ in 0..20 {
            solver.prepare_inputs(&ports, &env).expect("warmup prepare");
            let capacity = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
            black_box(capacity);
            solver
                .integrate(&ports, &env, &mut out)
                .expect("warmup integrate");
            out.clear();
        }
        assert_airflow_coupling(&solver);
        b.iter(|| {
            solver
                .prepare_inputs(black_box(&ports), black_box(&env))
                .expect("prepare");
            let capacity = solver.solve_ideal_capacity_for_target(ZONE, 22.0);
            black_box(capacity);
            solver
                .integrate(black_box(&ports), black_box(&env), black_box(&mut out))
                .expect("integrate");
            out.clear();
        });
    });

    group.finish();
}

/// The multi-window solar workload: a full step over the four-window zone.
/// The step's prepare build runs the solar stage of `build_input_vector`,
/// which distributes each window's transmitted beam and diffuse pool over
/// the zone's interior surfaces. The zone's beam weights are stamped once
/// per step and reused by every later window of the zone, so the per-window
/// marginal cost is the distribution arithmetic alone. A full step is used
/// rather than a bare `prepare_inputs` so the environment-half capture is
/// consumed by the integrate phase and the solar pass re-runs each
/// iteration instead of being adopted from the cache.
fn window_distribution_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("window_distribution");
    group.sample_size(200);

    let env = window_env();
    let ports = PortSlots::default();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    group.bench_function("four_window_zone_15min", |b| {
        let mut solver = window_solver(&env);
        for _ in 0..20 {
            solver
                .resolve(&ports, &env, std::time::Duration::from_secs(900), &mut out)
                .expect("warmup window resolve");
            out.clear();
        }
        b.iter(|| {
            solver
                .resolve(
                    black_box(&ports),
                    black_box(&env),
                    black_box(std::time::Duration::from_secs(900)),
                    black_box(&mut out),
                )
                .expect("window resolve");
            out.clear();
        });
    });

    group.finish();
}

/// The scheduled-flow nonzero-residual fixture: variants are baked at nominal
/// dry-air density, so runtime steps assemble a signed residual column and
/// switch variants across a multi-rate schedule, as production does.
fn scheduled_variant_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("scheduled_variant");
    group.sample_size(200);

    let flow_rates_m3_s = [0.1_f64, 0.2_f64];
    let mut env_low = bench_env();
    env_low
        .domains
        .schedule
        .payload_mut()
        .push(flow_rates_m3_s[0]);
    let mut env_high = bench_env();
    env_high
        .domains
        .schedule
        .payload_mut()
        .push(flow_rates_m3_s[1]);
    let ports = PortSlots::default();
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    group.bench_function("nonzero_residual_scheduled_variant_15min", |b| {
        let mut solver = scheduled_variant_solver(&env_low, &flow_rates_m3_s);
        for _ in 0..10 {
            solver
                .resolve(
                    &ports,
                    &env_low,
                    std::time::Duration::from_secs(900),
                    &mut out,
                )
                .expect("warmup scheduled low-rate resolve");
            out.clear();
            solver
                .resolve(
                    &ports,
                    &env_high,
                    std::time::Duration::from_secs(900),
                    &mut out,
                )
                .expect("warmup scheduled high-rate resolve");
            out.clear();
        }
        let last_coupling = solver.snapshot_state().last_coupling;
        assert!(
            !last_coupling.is_empty(),
            "the scheduled variant fixture must carry a nonzero residual column coupling"
        );
        assert!(
            last_coupling
                .iter()
                .any(|coupling| coupling.conductance_w_k != 0.0),
            "the residual scheduled-flow coupling must have nonzero conductance"
        );
        let mut toggle = false;
        b.iter(|| {
            let env = if toggle { &env_high } else { &env_low };
            toggle = !toggle;
            solver
                .resolve(
                    black_box(&ports),
                    black_box(env),
                    black_box(std::time::Duration::from_secs(900)),
                    black_box(&mut out),
                )
                .expect("scheduled resolve");
            out.clear();
        });
    });

    group.finish();
}

/// One multi-zone benchmark environment: `n` zones with alternating
/// temperatures so doorway buoyancy mixing is active, at the production
/// 900 s timestep and standard pressure.
fn multizone_env(n: usize, dt_s: f64) -> EnvironmentState {
    let mut env = env_with_irradiance(Vec::new());
    env.zones = (0..n)
        .map(|i| ZoneState {
            id: ZoneId(i as u16 + 1),
            temperature_c: if i % 2 == 0 { 24.0 } else { 18.0 },
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        })
        .collect();
    env.time_res = chrono::Duration::milliseconds((dt_s * 1000.0) as i64);
    env
}

/// The multi-zone benchmark fixture's continuous matrices: one air state per
/// zone, one outdoor input plus one sensible input column per zone, equal
/// exterior UA per zone, and a conductive partition chain between adjacent
/// zones.
fn multizone_matrices(n: usize) -> (nalgebra::DMatrix<f64>, nalgebra::DMatrix<f64>) {
    let c_zone = 547_000.0;
    let ua_ext = 43.0;
    let ua_partition = 32.0;
    let mut a_c = nalgebra::DMatrix::zeros(n, n);
    let mut b_c = nalgebra::DMatrix::zeros(n, n + 1);
    for i in 0..n {
        let mut diag = ua_ext;
        if i > 0 {
            diag += ua_partition;
            a_c[(i, i - 1)] = ua_partition / c_zone;
        }
        if i + 1 < n {
            diag += ua_partition;
            a_c[(i, i + 1)] = ua_partition / c_zone;
        }
        a_c[(i, i)] = -diag / c_zone;
        b_c[(i, 0)] = ua_ext / c_zone;
        b_c[(i, i + 1)] = 1.0 / c_zone;
    }
    (a_c, b_c)
}

fn multizone_doorways(n: usize) -> Vec<DoorwayConfig> {
    (0..n.saturating_sub(1))
        .map(|i| {
            DoorwayConfig::new(
                format!("bench-door-{i}-{}", i + 1),
                ZoneId(i as u16 + 1),
                ZoneId(i as u16 + 2),
                1.2,
                2.4,
                DoorwayOpenFraction::Constant(1.0),
            )
        })
        .collect()
}

fn multizone_ports(n: usize) -> PortSlots {
    PortSlots {
        thermal: (0..n)
            .map(|i| ThermalAccumulator::new(ZoneId(i as u16 + 1)))
            .collect(),
        ..Default::default()
    }
}

/// Build one `n`-zone coupled solver with doorway mixing, infiltration on
/// every zone, and conductive inter-zone partitions. The initialization
/// benchmark constructs the whole fixture (continuous matrices, ZOH
/// discretization, wiring, solver, and initial state restore).
fn make_multizone_solver(n: usize, env: &EnvironmentState, dt_s: f64) -> ThermalSolver {
    let (a_c, b_c) = multizone_matrices(n);
    let mapping = OutputMapping {
        output_count: n,
        node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping)
        .expect("multizone benchmark model is stable");
    let c_zone = 547_000.0;
    let wiring = StateSpaceWiring {
        zone_state_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_output_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i)).collect(),
        zone_sensible_input_indices: (0..n).map(|i| (ZoneId(i as u16 + 1), i + 1)).collect(),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: (0..n).map(|i| (ZoneId(i as u16 + 1), c_zone)).collect(),
        ..Default::default()
    };
    let config = ThermalSolverConfig {
        multi_zone: true,
        infiltration: (0..n)
            .map(|i| (ZoneId(i as u16 + 1), InfiltrationMethod::Ach { ach: 0.5 }))
            .collect(),
        doorways: multizone_doorways(n),
        ..ThermalSolverConfig::new(ZoneId(1))
    };
    let mut solver =
        ThermalSolver::new(model, wiring, config, dt_s, env, env.zones[0].temperature_c)
            .expect("multizone solver constructs");
    let mut snapshot = solver.snapshot_state();
    for (i, zone) in env.zones.iter().enumerate() {
        snapshot.x[i] = zone.temperature_c;
    }
    solver
        .restore_state(&snapshot)
        .expect("multizone initial temperatures restore");
    solver
}

fn multizone_step(
    solver: &mut ThermalSolver,
    ports: &PortSlots,
    env: &EnvironmentState,
    requests: &[IdealCapacityRequest],
    capacities: &mut Vec<(ZoneId, f64)>,
    out: &mut DomainUpdate,
) {
    solver
        .prepare_inputs(black_box(ports), black_box(env))
        .expect("multizone prepare");
    solver
        .solve_ideal_capacities_for_targets(requests, capacities)
        .expect("multizone simultaneous ideal solve");
    solver
        .integrate(black_box(ports), black_box(env), black_box(out))
        .expect("multizone integrate");
    black_box(&*capacities);
}

/// Multi-zone release benchmarks over `1`, `2`, `4`, and `8` zones: both
/// full initialization and the steady-state coupled step (prepare, joint
/// `K x K` ideal-HVAC solve, integrate) with open-doorway mixing and
/// infiltration. Stable benchmark IDs carry the fixture's state count `N` and
/// input count `U`; an explicit summary line names those dimensions and the
/// measured steady-state allocation count beside Criterion's init and step times.
fn multizone_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("multizone");
    group.sample_size(50);
    let dt_s = 900.0;
    for n in [1usize, 2, 4, 8] {
        let env = multizone_env(n, dt_s);
        let ports = multizone_ports(n);
        let requests: Vec<IdealCapacityRequest> = (0..n)
            .map(|i| IdealCapacityRequest {
                zone: ZoneId(i as u16 + 1),
                target_c: if i % 2 == 0 { 22.0 } else { 20.0 },
                cooling_band_c: None,
            })
            .collect();
        let state_count = n;
        let input_count = n + 1;

        let init_id = format!("init/zones_{n}_N{state_count}_U{input_count}");
        group.bench_function(init_id, |b| {
            b.iter(|| {
                let solver = make_multizone_solver(n, &env, dt_s);
                black_box(solver);
            });
        });

        let mut solver = make_multizone_solver(n, &env, dt_s);
        let mut capacities = Vec::with_capacity(n);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        for _ in 0..4 {
            multizone_step(
                &mut solver,
                &ports,
                &env,
                &requests,
                &mut capacities,
                &mut out,
            );
        }
        let before = thread_allocations().expect("the bench installs the counting allocator");
        for _ in 0..16 {
            multizone_step(
                &mut solver,
                &ports,
                &env,
                &requests,
                &mut capacities,
                &mut out,
            );
        }
        let after = thread_allocations().expect("the bench installs the counting allocator");
        let allocations = after - before;
        eprintln!(
            "multizone zones={n} N={state_count} U={input_count} steady_state_allocations={allocations}"
        );
        let step_id = format!("step/zones_{n}_N{state_count}_U{input_count}");
        group.bench_function(step_id, |b| {
            b.iter(|| {
                multizone_step(
                    &mut solver,
                    &ports,
                    &env,
                    &requests,
                    &mut capacities,
                    &mut out,
                );
            });
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = thermal_step_benchmark,
    prepare_solve_integrate_benchmark,
    window_distribution_benchmark,
    scheduled_variant_benchmark,
    multizone_benchmark,
}
criterion_main!(benches);
