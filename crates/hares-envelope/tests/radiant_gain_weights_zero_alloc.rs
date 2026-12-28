//! Zero-allocation proof for the thermal solver's hot loop.
//!
//! `thermal_solver_step_allocation_free_after_first_step` runs the dwelling's
//! per-step sequence (`prepare_inputs`, then three
//! `solve_ideal_capacity_for_target` calls for each of the two zones with a
//! sensible input, then `integrate`) and asserts that
//! the allocation bracket around the whole sequence reads zero over 100 steps
//! after the first. It runs twice, once with couplings active (the
//! column-coupled scalar solve through the preallocated Woodbury
//! factorization) and once with none (the uncoupled scalar solve), and also
//! brackets 100 calls of `ThermalSolver::resolve`.
//!
//! Zero allocations over a step proves the coupled path's preallocated
//! factorization and scratch storage need no heap traffic in steady state:
//! an accidental per-step allocation in coupling assembly, factorization
//! metadata, or the scalar tail would show. The per-step slot-map refresh is
//! covered by `solar_slot_map_rebuilt_only_on_surface_change` in the solver's
//! unit tests: the map is rebuilt only when the surface-id sequence changes.
//!
//! This file must be a separate test binary because `#[global_allocator]`
//! applies to the whole binary and would interfere with other tests.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::{
    AirflowControl, BoundaryCategory, ExteriorSurfaceInfo, InfiltrationMethod,
    InteriorLwrZoneConfig, InteriorSurfaceInfo, MechanicalVentilationParams,
    NaturalVentilationConfig, NaturalVentilationPolicy, OutputMapping, StateSpaceModel,
    StateSpaceWiring, ThermalSolver, ThermalSolverConfig, WindowSolarProperties,
};
use hares_physics::solar::OverhangGeometry;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    DomainSolver, DomainUpdate, EnvironmentState, GridState, PortSlots, SurfaceIrradiance,
    THERMAL_CATEGORY_COUNT, ThermalAccumulator, WeatherState, ZoneId, ZoneState,
};
use nalgebra::DMatrix;

mod common;

// ---------------------------------------------------------------------------
// Counting allocator: the workspace-shared per-thread counter, installed for
// this test binary.
// ---------------------------------------------------------------------------

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_env(zone_temp: f64, outdoor_temp: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![
            ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            },
            ZoneState {
                id: ZoneId(2),
                temperature_c: zone_temp - 2.0,
                humidity_ratio: 0.007,
                volume_m3: 120.0,
            },
        ],
        weather: WeatherState {
            outdoor_temp_c: outdoor_temp,
            outdoor_humidity_ratio: 0.004,
            wind_speed_m_s: 3.0,
            wind_dir_deg: 180.0,
            ground_temp_c: outdoor_temp,
            sky_temp_c: outdoor_temp - 5.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![SurfaceIrradiance {
                surface_id: 1,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            outdoor_wet_bulb_c: 0.0,
            outdoor_enthalpy_j_kg: 0.0,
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
        equipment_telemetry: HashMap::new(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
            .single()
            .expect("valid time"),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

/// The 4-state, 5-input model shared by the zero-allocation fixtures:
/// state 0 = zone 1 air, states 1 & 2 = wall nodes, state 3 = zone 2 air.
/// Inputs: 0 outdoor temp, 1 zone 1 sensible (HVAC), 2 wall 1 surface,
/// 3 wall 2 surface, 4 zone 2 sensible (HVAC). Each zone's sensible column
/// drives its air so the ideal-capacity solve's effective gain is non-zero.
fn step_model() -> StateSpaceModel {
    let a_c = DMatrix::from_row_slice(
        4,
        4,
        &[
            -1.0 / 50_000.0,
            0.0,
            0.0,
            0.0,
            0.0,
            -1.0 / 40_000.0,
            0.0,
            0.0,
            0.0,
            0.0,
            -1.0 / 30_000.0,
            0.0,
            0.0,
            0.0,
            0.0,
            -1.0 / 60_000.0,
        ],
    );
    let b_c = DMatrix::from_row_slice(
        4,
        5,
        &[
            1.0 / 50_000.0,
            1.0 / 50_000.0,
            0.0,
            0.0,
            0.0, // zone 1 air: outdoor + HVAC sensible drive
            0.0,
            0.0,
            1.0 / 40_000.0,
            0.0,
            0.0, // wall 1: surface input
            0.0,
            0.0,
            0.0,
            1.0 / 30_000.0,
            0.0, // wall 2: surface input
            1.0 / 60_000.0,
            0.0,
            0.0,
            0.0,
            1.0 / 60_000.0, // zone 2 air: outdoor + HVAC sensible drive
        ],
    );
    let mapping = OutputMapping {
        output_count: 2,
        node_to_output: vec![(0, 0, 1.0), (1, 3, 1.0)],
        input_to_output: vec![],
    };
    StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap()
}

fn step_wiring() -> StateSpaceWiring {
    StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 3)]),
        zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
        zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 4)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_drivers: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::new(),
        c_zone_j_k: HashMap::new(),
        node_capacitances: HashMap::new(),
        node_index: HashMap::new(),
    }
}

/// Zone 1's two interior LWR surfaces, so the radiant and solar
/// distributions are exercised on every step.
fn two_surface_lwr_zone() -> InteriorLwrZoneConfig {
    let mut zone = InteriorLwrZoneConfig {
        zone_id: ZoneId(1),
        surfaces: vec![
            InteriorSurfaceInfo {
                state_index: 1,
                input_index: 2,
                area_m2: 12.0,
                azimuth_deg: 180.0,
                tilt_deg: 90.0,
                emissivity: 0.90,
                radiation_frac: 0.8,
                rad_res_k_w: 250.0,
                solar_absorptance: 0.65,
                is_floor: false,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 2,
                input_index: 3,
                area_m2: 8.0,
                azimuth_deg: 180.0,
                tilt_deg: 90.0,
                emissivity: 0.65,
                radiation_frac: 0.7,
                rad_res_k_w: 175.0,
                solar_absorptance: 0.40,
                is_floor: false,
                driving_temp: None,
            },
        ],
        scriptf: None,
    };
    zone.compute_scriptf();
    zone
}

/// Build a two-zone `ThermalSolver` with two interior LWR surfaces in zone 1
/// so that `distribute_radiant_lwr_surfaces` is exercised on every step, and
/// a sensible input per zone whose B column drives that zone's air so
/// `solve_ideal_capacity_for_target` has a non-zero effective gain in each.
///
/// `infiltration` selects the coupling state of every step: non-empty produces
/// infiltration couplings (the identity-coupled solve path), empty gives the
/// uncoupled path.
fn make_solver(
    env: &EnvironmentState,
    infiltration: Vec<(ZoneId, InfiltrationMethod)>,
) -> ThermalSolver {
    let config = ThermalSolverConfig {
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        indoor_zone_id: ZoneId(1),
        window_properties: HashMap::new(),
        window_zone_ids: HashMap::new(),
        window_ids_sorted: Vec::new(),
        exterior_surfaces: vec![],
        interior_lwr_zones: vec![two_surface_lwr_zone()],
        infiltration,
        ventilation_flow_m3_s: 0.0,
        ventilation: MechanicalVentilationParams::default(),
        natural_ventilation: Vec::new(),
        doorways: Vec::new(),
        multi_zone: false,
        supply_duct_leakage_m3_s: 0.0,
        return_duct_leakage_m3_s: 0.0,
        interior_lwr_method: hares_envelope::InteriorLwrMethod::ScriptF,
        interior_solar_zones: Vec::new(),
        boundary_diagnostics: Vec::new(),
        interior_convection_surfaces: Vec::new(),
        interior_exchange: Default::default(),
        ideal_capacity_degraded_threshold: 3,
        ground_domains: Vec::new(),
        ground_interfaces: Vec::new(),
    };

    ThermalSolver::new(
        step_model(),
        step_wiring(),
        config,
        60.0,
        env,
        env.zones[0].temperature_c,
    )
    .unwrap()
}

/// Ideal-capacity targets solved per zone per step: several equipment
/// sharing a zone, as `SolverFeedbackActor::collect_and_solve` runs them.
/// The first solve of a step fills the shared prefix; the later ones reuse
/// it and run only the target-dependent tail.
const ZONE_TARGETS_C: [f64; 3] = [20.0, 21.0, 22.0];

/// A daytime environment with nonzero sun position and irradiance for two
/// windows in one zone (surfaces 10 and 20) and two opaque exterior surfaces
/// (11 simple, 12 iterative).
fn make_daytime_env(zone_temp: f64, outdoor_temp: f64) -> EnvironmentState {
    let mut env = make_env(zone_temp, outdoor_temp);
    env.weather.solar_altitude_deg = 45.0;
    env.weather.solar_azimuth_deg = 180.0;
    env.weather.sky_temp_c = outdoor_temp - 5.0;
    env.weather.solar_irradiance = vec![
        SurfaceIrradiance {
            surface_id: 10,
            direct_w_m2: 600.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 50.0,
            angle_of_incidence_rad: 0.3,
        },
        SurfaceIrradiance {
            surface_id: 20,
            direct_w_m2: 450.0,
            diffuse_w_m2: 90.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 0.5,
        },
        SurfaceIrradiance {
            surface_id: 11,
            direct_w_m2: 500.0,
            diffuse_w_m2: 80.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 0.0,
        },
        SurfaceIrradiance {
            surface_id: 12,
            direct_w_m2: 500.0,
            diffuse_w_m2: 80.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 0.0,
        },
    ];
    env
}

fn window_props(area_m2: f64, shgc: f64, winter_shgc: f64) -> WindowSolarProperties {
    WindowSolarProperties {
        shgc,
        winter_shgc,
        u_factor_w_m2_k: 1.8,
        area_m2,
        transmittance: 0.34,
        winter_transmittance: 0.28,
        radiation_frac: 0.45,
        glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, shgc),
        tilt_deg: 90.0,
        azimuth_deg: 180.0,
        overhang: None,
    }
}

/// The daytime fixture: two windows in zone 1, a window / simple-opaque /
/// iterative-opaque exterior surface set, and the two-surface interior LWR
/// zone, so one step exercises the prepared solar distribution and all three
/// exterior-longwave branches.
fn make_daytime_solver(env: &EnvironmentState) -> ThermalSolver {
    let mut wiring = step_wiring();
    wiring.solar_input_indices = HashMap::from([(10, 2), (20, 3)]);
    let overhang = OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid test overhang");

    let config = ThermalSolverConfig {
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        indoor_zone_id: ZoneId(1),
        window_properties: HashMap::from([
            (
                10,
                WindowSolarProperties {
                    overhang: Some(overhang),
                    ..window_props(4.0, 0.4, 0.35)
                },
            ),
            (20, window_props(3.0, 0.5, 0.45)),
        ]),
        window_zone_ids: HashMap::from([(10, ZoneId(1)), (20, ZoneId(1))]),
        window_ids_sorted: vec![10, 20],
        exterior_surfaces: vec![
            ExteriorSurfaceInfo {
                surface_id: 10,
                state_index: 0,
                input_index: 1,
                area_m2: 4.0,
                emissivity: 0.84,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Window),
                u_factor_w_m2_k: 1.8,
                h_out_w_m2_k: 20.0,
                sky_dome_factor: overhang.sky_dome_factor(),
            },
            ExteriorSurfaceInfo {
                surface_id: 11,
                state_index: 1,
                input_index: 2,
                area_m2: 15.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.7,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 0.0,
                sky_dome_factor: 1.0,
            },
            ExteriorSurfaceInfo {
                surface_id: 12,
                state_index: 2,
                input_index: 3,
                area_m2: 15.0,
                emissivity: 0.9,
                tilt_deg: 0.0,
                azimuth_deg: 0.0,
                rad_frac: 0.5,
                rad_res_k_w: 0.01,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.7,
                boundary_category: Some(BoundaryCategory::Roof),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 0.0,
                sky_dome_factor: 1.0,
            },
        ],
        interior_lwr_zones: vec![two_surface_lwr_zone()],
        infiltration: vec![],
        ventilation_flow_m3_s: 0.0,
        ventilation: MechanicalVentilationParams::default(),
        natural_ventilation: Vec::new(),
        doorways: Vec::new(),
        multi_zone: false,
        supply_duct_leakage_m3_s: 0.0,
        return_duct_leakage_m3_s: 0.0,
        interior_lwr_method: hares_envelope::InteriorLwrMethod::ScriptF,
        interior_solar_zones: Vec::new(),
        boundary_diagnostics: Vec::new(),
        interior_convection_surfaces: Vec::new(),
        interior_exchange: Default::default(),
        ideal_capacity_degraded_threshold: 3,
        ground_domains: Vec::new(),
        ground_interfaces: Vec::new(),
    };

    ThermalSolver::new(
        step_model(),
        wiring,
        config,
        60.0,
        env,
        env.zones[0].temperature_c,
    )
    .unwrap()
}

/// A two-zone `ThermalSolver` with a ground B-matrix column, per-zone
/// infiltration, and balanced mechanical ventilation: every step exercises
/// the ground-temperature registry, the airflow solve's cache, and the
/// HRV/ERV recovery/flow setters the dwelling writes each step.
fn make_ground_airflow_solver(
    env: &EnvironmentState,
    policy: Option<NaturalVentilationPolicy>,
) -> ThermalSolver {
    let mut wiring = step_wiring();
    // A ground column (input 2, the wall-1 surface column): the witness only
    // needs the per-step Kusuda write to run.
    wiring.ground_temp_input_indices = vec![2];
    wiring.ground_drivers = vec![hares_envelope::GroundDriver::legacy_kusuda(0.5)];

    let mut natural_ventilation = NaturalVentilationConfig::from_window_area(2.0);
    if let Some(policy) = policy {
        natural_ventilation.policy = policy;
    }
    let config = ThermalSolverConfig {
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        indoor_zone_id: ZoneId(1),
        window_properties: HashMap::new(),
        window_zone_ids: HashMap::new(),
        window_ids_sorted: Vec::new(),
        exterior_surfaces: vec![],
        interior_lwr_zones: vec![two_surface_lwr_zone()],
        infiltration: vec![
            (ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 }),
            (ZoneId(2), InfiltrationMethod::Ach { ach: 0.3 }),
        ],
        ventilation_flow_m3_s: 0.05,
        ventilation: MechanicalVentilationParams {
            balanced: true,
            sensible_recovery_efficiency: 0.7,
            latent_recovery_efficiency: 0.5,
            ..MechanicalVentilationParams::default()
        },
        natural_ventilation: vec![(ZoneId(1), natural_ventilation)],
        doorways: Vec::new(),
        multi_zone: false,
        supply_duct_leakage_m3_s: 0.0,
        return_duct_leakage_m3_s: 0.0,
        interior_lwr_method: hares_envelope::InteriorLwrMethod::ScriptF,
        interior_solar_zones: Vec::new(),
        boundary_diagnostics: Vec::new(),
        interior_convection_surfaces: Vec::new(),
        interior_exchange: Default::default(),
        ideal_capacity_degraded_threshold: 3,
        ground_domains: Vec::new(),
        ground_interfaces: Vec::new(),
    };

    ThermalSolver::new(
        step_model(),
        wiring,
        config,
        60.0,
        env,
        env.zones[0].temperature_c,
    )
    .unwrap()
}

/// One step of the dwelling's sequence: `prepare_inputs`, then
/// `solve_ideal_capacity_for_target` for every target of every zone with a
/// sensible input, then `integrate`.
fn run_dwelling_step(
    solver: &mut ThermalSolver,
    sensible_zones: &[ZoneId],
    ports: &PortSlots,
    env: &EnvironmentState,
    out: &mut DomainUpdate,
) {
    solver.prepare_inputs(ports, env).unwrap();
    for &zone in sensible_zones {
        for target_c in ZONE_TARGETS_C {
            let _capacity = solver.solve_ideal_capacity_for_target(zone, target_c);
        }
    }
    solver.integrate(ports, env, out).unwrap();
}

// ---------------------------------------------------------------------------
// Zero-allocation test: the hot loop performs no heap allocation
// ---------------------------------------------------------------------------

/// The allocation bracket around the dwelling's per-step sequence
/// (`prepare_inputs` → three `solve_ideal_capacity_for_target` calls per
/// zone → `integrate`) reads ZERO over 100 steps after the first, with couplings
/// active (column-coupled Woodbury solve) and without (uncoupled solve), and around
/// 100 calls of `ThermalSolver::resolve`. Factorization cache hits are covered
/// separately by the solver's Woodbury factorization counter test, because the
/// in-place Woodbury factorization allocates nothing either way.
#[test]
fn thermal_solver_step_allocation_free_after_first_step() {
    // Non-zero infiltration conductance keeps a coupling entry alive on every
    // step, which routes the ideal-capacity solve through the
    // identity-coupled path and the step through the coupled integrator.
    let couplings_active: Vec<(ZoneId, InfiltrationMethod)> = vec![
        (ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 }),
        (ZoneId(2), InfiltrationMethod::Ach { ach: 0.3 }),
    ];
    let none: Vec<(ZoneId, InfiltrationMethod)> = Vec::new();

    for (couplings_active, infiltration) in [(false, none), (true, couplings_active)] {
        let scenario = if couplings_active {
            "couplings active (column-coupled Woodbury solve)"
        } else {
            "no couplings (uncoupled solve)"
        };

        let env = make_env(20.0, 0.0);
        let mut solver = make_solver(&env, infiltration);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        // Every zone with a sensible input: the ideal-capacity solves run
        // for each of them, as the dwelling does between its two phases.
        let sensible_zones: Vec<ZoneId> = solver
            .wiring()
            .zone_sensible_input_indices
            .keys()
            .copied()
            .collect();
        assert_eq!(sensible_zones.len(), 2, "both zones must be solved");

        // Port with a non-zero radiant gain to ensure the distribution path is taken.
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 50.0,
                radiant_gain_w: 100.0,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        // Warm-up step: grows the last one-time buffers (coupling vecs, the
        // latent map's table, the output payload slot) so the bracket below
        // measures steady state.
        run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);

        // The per-thread counter cannot be reset, so the hot loop is counted
        // as a delta between two reads on this thread.
        let before = thread_allocations().expect("the test installs the counting allocator");
        for _ in 0..100 {
            run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);
        }
        let after = thread_allocations().expect("the test installs the counting allocator");
        let step_allocs = after - before;
        assert_eq!(
            step_allocs, 0,
            "{scenario}: the dwelling's per-step sequence (prepare_inputs, \
             three solve_ideal_capacity_for_target calls per zone, \
             integrate) allocated \
             {step_allocs} times over 100 steps after the first; expected \
             zero: a step of the thermal solver's hot loop must not touch \
             the heap."
        );

        // `resolve` (prepare + integrate, the non-dwelling caller path) must
        // be allocation-free over the same steady state.
        let before = thread_allocations().expect("the test installs the counting allocator");
        for _ in 0..100 {
            solver
                .resolve(&ports, &env, Duration::from_secs(60), &mut out)
                .unwrap();
        }
        let after = thread_allocations().expect("the test installs the counting allocator");
        let resolve_allocs = after - before;
        assert_eq!(
            resolve_allocs, 0,
            "{scenario}: ThermalSolver::resolve allocated {resolve_allocs} \
             times over 100 calls; expected zero (the hot loop must not \
             touch the heap)."
        );
    }
}

/// A daytime multi-window solar and exterior/interior-longwave step is
/// allocation-free in steady state. The nighttime witness above covers the
/// orchestration with empty `exterior_surfaces`/`interior_solar_zones`; this
/// one drives the prepared per-zone beam weights, the pre-resolved irradiance
/// slots, all three exterior-longwave branches, and the window diffuse
/// distribution.
#[test]
fn daytime_solar_and_longwave_step_allocation_free() {
    let env = make_daytime_env(20.0, 5.0);
    let mut solver = make_daytime_solver(&env);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let sensible_zones: Vec<ZoneId> = solver
        .wiring()
        .zone_sensible_input_indices
        .keys()
        .copied()
        .collect();
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator {
            zone: ZoneId(1),
            sensible_gain_w: 50.0,
            radiant_gain_w: 100.0,
            latent_gain_w: 0.0,
            shortwave_gain_w: 30.0,
            sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            radiant_by_category: [100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
        }],
        ..Default::default()
    };

    // Warm-up step: grows the one-time buffers (diag vectors, the coupling
    // vecs, the latent map's table) so the bracket below measures steady
    // state.
    run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);

    // The fixture must actually drive the paths this witness guards, not just
    // run a step that happens to allocate nothing.
    let gains = solver.component_gains();
    assert!(
        gains.window_solar_w > 0.0,
        "the daytime fixture must inject window solar, got {}",
        gains.window_solar_w
    );
    assert!(
        gains.opaque_solar_lwr_w > 0.0,
        "the daytime fixture must inject opaque exterior solar/LWR, got {}",
        gains.opaque_solar_lwr_w
    );

    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..100 {
        run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let step_allocs = after - before;
    assert_eq!(
        step_allocs, 0,
        "the daytime per-step sequence (multi-window solar, exterior solar, \
         all three exterior-longwave branches, interior longwave, and the \
         short-wave port distribution) allocated {step_allocs} times over \
         100 steps after the first; expected zero."
    );

    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..100 {
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let resolve_allocs = after - before;
    assert_eq!(
        resolve_allocs, 0,
        "the daytime ThermalSolver::resolve allocated {resolve_allocs} times \
         over 100 calls; expected zero."
    );
}

/// The ground-temperature registry and the airflow cache allocate nothing in
/// steady state, across both their hit and miss paths, with the HRV/ERV
/// setters written every step as the dwelling does.
#[test]
fn ground_and_airflow_caches_allocate_nothing_in_steady_state() {
    // Warm, dry conditions keep the AFN path active through both cache hits
    // and misses, rather than measuring only the infiltration/forced-flow path.
    let mut env = make_env(26.0, 15.0);
    // A non-zero amplitude makes a day-of-year move change the ground
    // temperatures, so the registry's recompute path is exercised.
    env.weather.ground_t_amplitude_c = 8.0;
    let mut solver = make_ground_airflow_solver(&env, None);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let sensible_zones: Vec<ZoneId> = solver
        .wiring()
        .zone_sensible_input_indices
        .keys()
        .copied()
        .collect();
    let ports = PortSlots {
        thermal: vec![ThermalAccumulator {
            zone: ZoneId(1),
            sensible_gain_w: 50.0,
            radiant_gain_w: 100.0,
            latent_gain_w: 0.0,
            shortwave_gain_w: 0.0,
            sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            radiant_by_category: [100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
        }],
        ..Default::default()
    };

    // Warm-up: grows the one-time cache buffers (the identity zone snapshot,
    // the latent map's table, the coupling vecs).
    run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);

    // The fixture must actually drive the guarded paths, not just run a step
    // that happens to allocate nothing.
    let gains = solver.component_gains();
    assert!(
        gains.total_airflow_m3_s > 0.0,
        "the fixture must drive the airflow solve, got {} m3/s",
        gains.total_airflow_m3_s
    );
    assert!(
        gains.air_density_kg_m3 > 0.0,
        "the fixture must report the airflow solve's density, got {}",
        gains.air_density_kg_m3
    );
    assert!(
        gains.natural_vent_m3_s > 0.0,
        "the fixture must drive natural ventilation, got {} m3/s",
        gains.natural_vent_m3_s
    );
    assert!(
        gains.driving_ground_temp_c != 0.0,
        "the fixture must drive the ground-temperature registry, got {}",
        gains.driving_ground_temp_c
    );

    let before = thread_allocations().expect("the test installs the counting allocator");
    for step in 0..100 {
        // Step 3c: the equipment writes the effective recovery/flow every
        // step; unchanged values must not allocate or void the cache.
        solver.set_ventilation_recovery(0.7, 0.5).unwrap();
        solver.set_ventilation_flow(0.05).unwrap();
        // Move the ground weather every ten steps: the registry recomputes
        // (its miss path) and then serves ten steps from the cache (hit path).
        env.weather.day_of_year = 1.0 + (step / 10) as f64;
        run_dwelling_step(&mut solver, &sensible_zones, &ports, &env, &mut out);
        // The dwelling commits the zone temperatures and humidity ratios.
        // Alternating one humidity ratio guarantees that the next step's
        // prepare build misses and its integrate build hits, even after the
        // temperatures reach a fixed point.
        env.zones[0].temperature_c = out.zone_temperatures_c[0].1;
        env.zones[1].temperature_c = out.zone_temperatures_c[1].1;
        env.zones[0].humidity_ratio = 0.008 + 0.0001 * (step % 2) as f64;
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let step_allocs = after - before;
    assert_eq!(
        step_allocs, 0,
        "the per-step sequence with ground and airflow caches active (both \
         hit and miss paths, with per-step HRV/ERV setter writes) allocated \
         {step_allocs} times over 100 steps after the first; expected zero."
    );
}

/// Repeated open and closed prepares with a stateless schedule reuse their
/// environment, airflow and output buffers without steady-state allocation.
#[test]
fn natural_ventilation_reprepare_allocation_free_after_warmup() {
    let env = make_env(26.0, 15.0);
    let policy = NaturalVentilationPolicy::Scheduled {
        schedule: hares_types::ScheduleSource::DailyProfile {
            weekday: [0.5; 24],
            weekend: [0.5; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        },
        max_outdoor_humidity_ratio: None,
        min_outdoor_temp_c: None,
        max_outdoor_temp_c: None,
    };
    let mut solver = make_ground_airflow_solver(&env, Some(policy));
    let ports = PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        ..Default::default()
    };
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let open = AirflowControl::default();
    let closed = AirflowControl {
        close_windows_for_hvac: true,
        hvac_delivery_call: true,
        actual_dehumidifier_active: None,
    };

    // Grow both control states' cache and output buffers before measuring.
    for _ in 0..3 {
        solver
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        solver
            .prepare_inputs_with_control(&ports, &env, closed)
            .unwrap();
        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
    }
    solver
        .prepare_inputs_with_control(&ports, &env, open)
        .unwrap();
    assert!(
        solver.last_prepared_natural_vent_flow_m3_s() > 0.0,
        "the fixture must exercise an active scheduled AFN solve"
    );
    solver
        .prepare_inputs_with_control(&ports, &env, closed)
        .unwrap();
    solver
        .integrate_with_control(&ports, &env, &mut out, closed)
        .unwrap();

    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..100 {
        solver
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        solver
            .prepare_inputs_with_control(&ports, &env, closed)
            .unwrap();
        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "open prepare, closed re-prepare and closed integrate must not allocate in steady state"
    );
}

/// The lightweight duct-context preview plus the single closed committing
/// prepare and closed integrate reuse every buffer in steady state: the
/// preview runs no full prepare and writes only the returned context.
#[test]
fn preview_duct_context_single_prepare_allocation_free_after_warmup() {
    let env = make_env(26.0, 15.0);
    let policy = NaturalVentilationPolicy::Scheduled {
        schedule: hares_types::ScheduleSource::DailyProfile {
            weekday: [0.5; 24],
            weekend: [0.5; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        },
        max_outdoor_humidity_ratio: None,
        min_outdoor_temp_c: None,
        max_outdoor_temp_c: None,
    };
    let mut solver = make_ground_airflow_solver(&env, Some(policy));
    let ports = PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        ..Default::default()
    };
    let mut out = DomainUpdate::empty(hares_types::THERMAL);
    let closed = AirflowControl {
        close_windows_for_hvac: true,
        hvac_delivery_call: true,
        actual_dehumidifier_active: None,
    };

    for _ in 0..3 {
        solver
            .preview_duct_step_context(&ports, &env, Some(0.05))
            .unwrap();
        solver
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, Some(0.05))
            .unwrap();
        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
    }
    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..100 {
        solver
            .preview_duct_step_context(&ports, &env, Some(0.05))
            .unwrap();
        solver
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, Some(0.05))
            .unwrap();
        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "preview, single closed prepare, and closed integrate must not allocate in steady state"
    );
}

/// The conservative upward floor buoyancy projection and the ideal-capacity
/// fixed point that folds it into the delivered share are allocation-free in
/// steady state: the per-step response-vector selection, the
/// coupling-diagonal aggregation, the bracketed scalar solve, and the base
/// next-step adjustment all reuse solver-owned buffers.
#[test]
fn floor_buoyancy_projection_step_allocation_free() {
    const DT: f64 = 60.0;
    let (mut solver, env, wiring) = common::floor_buoyancy_solver(DT, 24.0, 17.0, 20.0, true);
    // Establish a cold concrete core and grow the one-time buffers.
    common::warm_zone_above_slab(&mut solver, &env, DT, 400.0, 24);

    let ports = common::radiant_ports(2000.0);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    // The dwelling's two-phase sequence: prepare (which projects the
    // buoyancy), the ideal-capacity solve (which folds the same transfer in),
    // then integrate (which rebuilds it).
    let step = |solver: &mut ThermalSolver, out: &mut DomainUpdate| {
        solver.prepare_inputs(&ports, &env).unwrap();
        let _ = solver.solve_ideal_capacity_for_target(common::ZONE, 26.0);
        solver.integrate(&ports, &env, out).unwrap();
    };

    // Warm-up step: the projection and the fold run and grow any remaining
    // one-time buffers so the bracket below measures steady state.
    step(&mut solver, &mut out);
    assert!(
        solver.last_u_debug()[wiring.zone_col] > 0.0,
        "the fixture must activate the buoyancy projection"
    );

    let before = thread_allocations().expect("the test installs the counting allocator");
    for _ in 0..100 {
        step(&mut solver, &mut out);
    }
    let after = thread_allocations().expect("the test installs the counting allocator");
    let step_allocs = after - before;
    assert_eq!(
        step_allocs, 0,
        "the buoyancy projection and its ideal-capacity fold allocated \
         {step_allocs} times over 100 steps after the first; expected zero."
    );
}

/// The combined exact-T^4 longwave, dynamic ISO 15099 window-convection, and
/// TARP projection plus its ideal-capacity fold run allocation-free in steady
/// state: every scratch buffer is construction-sized, the capacity root solve
/// is stack-only, and the fixed-point iterates reuse the solver's vectors.
#[test]
fn interior_exchange_projection_and_capacity_fold_allocate_nothing_in_steady_state() {
    let (mut solver, env, _fixture) =
        common::interior_exchange_solver(900.0, 24.0, 0.0, true, true);
    let ports = common::convective_ports(400.0);
    let mut out = DomainUpdate::empty(hares_types::THERMAL);

    for _ in 0..6 {
        solver.prepare_inputs(&ports, &env).expect("warmup prepare");
        let capacity = solver.solve_ideal_capacity_for_target(common::ZONE, 22.0);
        std::hint::black_box(capacity);
        solver
            .integrate(&ports, &env, &mut out)
            .expect("warmup integrate");
        out.clear();
    }

    let before = thread_allocations().expect("the counting allocator is installed");
    for _ in 0..10 {
        solver
            .prepare_inputs(&ports, &env)
            .expect("steady-state prepare");
        for _ in 0..3 {
            let capacity = solver.solve_ideal_capacity_for_target(common::ZONE, 22.0);
            std::hint::black_box(capacity);
        }
        solver
            .integrate(&ports, &env, &mut out)
            .expect("steady-state integrate");
        out.clear();
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    let allocations = after - before;
    assert_eq!(
        allocations, 0,
        "the interior-exchange projection and ideal-capacity fold allocated {allocations} times \
         across 10 steady-state steps; expected zero"
    );
}
