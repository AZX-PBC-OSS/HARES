//! Shared fixtures for the thermal-solver integration tests.
//!
//! Kept in `tests/common/` so the floor buoyancy fixture is defined once and
//! consumed by both the physics regression suite and the zero-allocation
//! witness, rather than copy-pasted per test binary.
//!
//! Each consuming test binary uses a subset of these helpers, so the module
//! allows dead code rather than warning per binary about the helpers its
//! sibling uses.
#![allow(dead_code)]

use std::collections::HashMap;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_envelope::boundary_rc::{
    BoundaryInput, ExteriorTarget, InteriorLwrMethod, PrecomputedRCLayer,
    TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT, ZoneInput, assemble_building_rc,
    derive_zone_capacitances,
};
use hares_envelope::{
    BoundaryCategory, BoundaryDiagnosticInfo, ExteriorSurfaceInfo, FloatingSurfaceSchurMap,
    FloorBuoyancySurface, InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, NodeId, OutputMapping,
    StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig, WindowSolarProperties,
};
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
    ZoneState,
};
use nalgebra::DMatrix;

/// The single conditioned zone the fixtures build.
pub const ZONE: ZoneId = ZoneId(1);

/// Input columns and geometry of the floor buoyancy fixture.
pub struct FloorBuoyancyWiring {
    pub surface_col: usize,
    pub zone_col: usize,
    pub zone_state_row: usize,
    pub schur: FloatingSurfaceSchurMap,
}

/// A one-zone environment for the floor buoyancy fixture.
pub fn floor_buoyancy_env(zone_init_c: f64, ground_temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: zone_init_c,
            humidity_ratio: 0.008,
            volume_m3: 54.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 30.0,
            outdoor_humidity_ratio: 0.004,
            outdoor_wet_bulb_c: 25.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c,
            sky_temp_c: 20.0,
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
            ground_t_mean_c: ground_temp_c,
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
        time_res: chrono::Duration::seconds(300),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    }
}

/// Builds a one-zone solver whose concrete slab is wired with the exact
/// StarMesh Schur surface map and a floor buoyancy surface entry, so the
/// upward buoyancy projection runs on the real assembled network.
///
/// The slab's interior film is the ASHRAE Simple winter downward floor value
/// (`1 / 0.948 m²·K/W`), matching the production static film the projection
/// enhances above. The radiant port gain reaches the surface column through
/// `interior_solar_zones` with `radiation_frac = 1.0`. `enable_buoyancy`
/// selects whether the projection entry is wired, so the same fixture can
/// witness the projection's effect or isolate the surrounding accounting.
pub fn floor_buoyancy_solver(
    dt_s: f64,
    zone_init_c: f64,
    ground_temp_c: f64,
    area_m2: f64,
    enable_buoyancy: bool,
) -> (ThermalSolver, EnvironmentState, FloorBuoyancyWiring) {
    floor_buoyancy_solver_with_window_column(
        dt_s,
        zone_init_c,
        ground_temp_c,
        area_m2,
        enable_buoyancy,
        WindowSolarMode::SeparateColumn,
        0.8,
    )
}

/// Window routing and distribution choices for the design-day fixture.
#[derive(Clone, Copy)]
pub enum WindowSolarMode {
    /// A separate, otherwise unused solar column with interior distribution.
    SeparateColumn,
    /// The zone's sensible column with interior distribution.
    SharedColumn,
    /// The zone's sensible column with no interior distribution.
    SharedColumnWithoutDistribution,
}

/// Variant whose window routing and distribution can be varied without
/// changing the assembled slab network.
pub fn floor_buoyancy_solver_with_window_column(
    dt_s: f64,
    zone_init_c: f64,
    ground_temp_c: f64,
    area_m2: f64,
    enable_buoyancy: bool,
    window_mode: WindowSolarMode,
    window_shgc: f64,
) -> (ThermalSolver, EnvironmentState, FloorBuoyancyWiring) {
    let window_uses_zone_column = !matches!(window_mode, WindowSolarMode::SeparateColumn);
    let distribute_window_solar = !matches!(
        window_mode,
        WindowSolarMode::SharedColumnWithoutDistribution
    );
    let zone_caps = derive_zone_capacitances(
        &[ZoneInput {
            floor_area_m2: Some(area_m2),
            volume_m3: Some(area_m2 * 2.7),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }],
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .unwrap();

    let r_film_int = 1.0 / 0.948;
    let boundaries = vec![BoundaryInput {
        area_m2,
        interior_zone_idx: 0,
        exterior: ExteriorTarget::Ground,
        material_layers: vec![],
        precomputed_rc: vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 0.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.2,
                capacitance_kj_m2_k: 5.0,
            },
        ],
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 2.5,
        r_film_interior_m2_k_w: r_film_int,
        r_film_exterior_m2_k_w: 0.0,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    }];

    let (rc, _) = assemble_building_rc(&boundaries, 1, &zone_caps, InteriorLwrMethod::StarMesh)
        .expect("slab RC assembly");
    let schur = rc
        .surface_schur_maps
        .get(&0)
        .expect("the slab carries a surface Schur map")
        .clone();

    let n_states = rc.a_c.nrows();
    let n_ext = rc.b_ext.ncols();
    let surface_col = n_ext;
    let zone_col = n_ext + 1;
    let window_col = if window_uses_zone_column {
        zone_col
    } else {
        n_ext + 2
    };
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_ext + 3);
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = rc.b_ext[(row, col)];
        }
    }
    let mut c_by_row = vec![0.0_f64; n_states];
    for (node, &row) in &rc.node_index {
        c_by_row[row] = rc.node_capacitances[node];
    }
    for &(row, weight) in &schur.state_weights {
        b_c[(row, surface_col)] = weight / c_by_row[row];
    }
    let zone_row = rc.zone_state_rows[0];
    let c_zone = c_by_row[zone_row];
    b_c[(zone_row, zone_col)] = 1.0 / c_zone;

    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(zone_row, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&rc.a_c, &b_c, dt_s, &mapping).unwrap();

    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, zone_row)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, zone_col)]),
        outdoor_temp_input_indices: rc.outdoor_col.into_iter().collect(),
        ground_temp_input_indices: rc.ground_cols.iter().map(|(_, c)| *c).collect(),
        ground_drivers: rc.ground_cols.iter().map(|(d, _)| *d).collect(),
        indoor_temp_input_indices: vec![],
        solar_input_indices: HashMap::from([(99, window_col)]),
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        node_capacitances: rc.node_capacitances.clone(),
        node_index: rc.node_index.clone(),
    };

    let tilt_deg = 180.0_f64;
    let abs_cos = libm::cos(tilt_deg.to_radians()).abs();
    let c_up = 9.482 / (7.238 - abs_cos);
    let h_static = 0.948;
    let surface = FloorBuoyancySurface {
        surface_input_col: surface_col,
        zone_state_row: zone_row,
        zone_input_col: zone_col,
        diagnostic_index: Some(0),
        area_m2,
        c_up_w_m2_k43: c_up,
        h_static_w_m2_k: h_static,
        x_thresh_k: (h_static / c_up).powi(3),
        r_th_k_w: schur.r_th_k_w,
        temp_from_state: schur.state_weights.clone(),
        temp_from_ext: schur.ext_weights.clone(),
        cross_surface_inputs: Vec::new(),
    };
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        window_properties: HashMap::from([(
            99,
            WindowSolarProperties {
                shgc: window_shgc,
                winter_shgc: 0.7,
                u_factor_w_m2_k: 1.8,
                area_m2: 20.0,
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
        boundary_diagnostics: vec![BoundaryDiagnosticInfo::RCNode {
            inner_state_index: rc.node_index[&rc.layer_info[&0].inner_node],
            zone_id: ZONE,
            area_m2,
            tilt_deg,
            radiation_frac: 0.5,
            category: BoundaryCategory::Floor,
        }],
        interior_solar_zones: if distribute_window_solar {
            vec![InteriorSolarZoneConfig {
                zone_id: ZONE,
                surfaces: vec![InteriorSolarSurfaceInfo {
                    input_index: Some(surface_col),
                    area_m2,
                    solar_absorptance: 0.9,
                    radiation_frac: 1.0,
                    is_floor: true,
                    tilt_deg,
                    azimuth_deg: 180.0,
                }],
            }]
        } else {
            Vec::new()
        },
        floor_buoyancy_surfaces: if enable_buoyancy {
            vec![surface]
        } else {
            Vec::new()
        },
        ..ThermalSolverConfig::new(ZoneId(1))
    };

    let mut env = floor_buoyancy_env(zone_init_c, ground_temp_c);
    // Keep the environment's declared timestep aligned with the solver's, so
    // the inherent `prepare_inputs`/`integrate` entry points pass their
    // runtime-timestep check for any fixture timestep.
    env.time_res = chrono::Duration::milliseconds((dt_s * 1000.0) as i64);
    let solver =
        ThermalSolver::new(model, wiring, config, dt_s, &env, zone_init_c).expect("solver init");
    (
        solver,
        env,
        FloorBuoyancyWiring {
            surface_col,
            zone_col,
            zone_state_row: zone_row,
            schur,
        },
    )
}

/// The one-zone environment the thermal pathway and design-day fixtures use.
pub fn design_day_env(zone_temp: f64, outdoor_temp: f64, ground_temp: f64) -> EnvironmentState {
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
        time_res: chrono::Duration::seconds(300),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    }
}

/// Builds the two-node zone-air (state 0, input column 1) plus wall-mass
/// (state 1) RC model shared by the coupled port-receipt oracle and the
/// opaque-surface design-day sizing fixtures. `split_wall_input` adds a
/// second wall input column so one wall node can carry two exterior faces.
pub fn two_node_zone_wall_model(
    dt_s: f64,
    split_wall_input: bool,
) -> (StateSpaceModel, StateSpaceWiring, Vec<f64>) {
    two_node_zone_wall_model_with_wall_capacitance(dt_s, split_wall_input, 500_000.0)
}

/// Same two-node model with a caller-selected wall capacitance, so a
/// coarse-timestep design-day fixture with a large exterior surface keeps the
/// explicit exterior exchange inside its stable region while steady-state
/// sizing is unchanged.
pub fn two_node_zone_wall_model_with_wall_capacitance(
    dt_s: f64,
    split_wall_input: bool,
    c_wall: f64,
) -> (StateSpaceModel, StateSpaceWiring, Vec<f64>) {
    two_node_zone_wall_model_with_parameters(dt_s, split_wall_input, c_wall, 100.0)
}

/// Same two-node model with caller-selected wall capacitance and zone-wall
/// conductance for fixtures whose exterior surface carries a large explicit
/// live-convection exchange at coarse timesteps.
pub fn two_node_zone_wall_model_with_parameters(
    dt_s: f64,
    split_wall_input: bool,
    c_wall: f64,
    g_zone_wall: f64,
) -> (StateSpaceModel, StateSpaceWiring, Vec<f64>) {
    let c_zone = 200_000.0_f64;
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
    let b_c = if split_wall_input {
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
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
    let wiring = StateSpaceWiring {
        zone_state_indices: HashMap::from([(ZONE, 0)]),
        zone_output_indices: HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        c_zone_j_k: HashMap::from([(ZONE, c_zone)]),
        node_capacitances: HashMap::from([(NodeId(0), c_zone), (NodeId(1), c_wall)]),
        node_index: HashMap::from([(NodeId(0), 0), (NodeId(1), 1)]),
        ..Default::default()
    };
    (model, wiring, vec![c_zone, c_wall])
}

/// Zone-to-wall conductance [W/K] of the opaque-surface design-day fixture.
/// Large enough that the wall node tracks the zone target closely at the
/// coarse 3600 s step, isolating the rad_frac current-divider split from the
/// nonlinear skin convection response.
pub const DESIGN_DAY_ZONE_WALL_CONDUCTANCE_W_K: f64 = 50_000.0;
/// Wall-node capacitance [J/K] of the opaque-surface design-day fixture.
pub const DESIGN_DAY_WALL_CAPACITANCE_J_K: f64 = 5_000_000.0;

/// Builds the opaque-surface design-day fixture used by the design-day and
/// DC-gain autosizing tests and the failed-step rollback tests.
pub fn design_day_solver_with_opaque_surface(
    rad_frac: Option<f64>,
    absorptance: f64,
) -> ThermalSolver {
    design_day_solver_with_opaque_surface_emissivity(rad_frac, absorptance, 0.9)
}

pub fn design_day_solver_with_opaque_surface_emissivity(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
) -> ThermalSolver {
    design_day_solver_with_opaque_surface_skin(rad_frac, absorptance, emissivity, 0.0, 1)
}

pub fn design_day_solver_with_opaque_surface_skin(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
    rad_res_k_w: f64,
    _n_iter: u32,
) -> ThermalSolver {
    design_day_solver_with_opaque_surface_layout(
        rad_frac,
        absorptance,
        emissivity,
        rad_res_k_w,
        false,
    )
}

pub fn design_day_solver_with_opaque_surface_layout(
    rad_frac: Option<f64>,
    absorptance: f64,
    emissivity: f64,
    rad_res_k_w: f64,
    split_surface: bool,
) -> ThermalSolver {
    let (model, wiring, _) = two_node_zone_wall_model_with_parameters(
        3600.0,
        split_surface,
        DESIGN_DAY_WALL_CAPACITANCE_J_K,
        DESIGN_DAY_ZONE_WALL_CONDUCTANCE_W_K,
    );
    let mut env = design_day_env(21.0, -10.0, -10.0);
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
                    baseline_conductance_w_k: 0.0,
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

pub fn prepared_iterative_exterior_solver() -> (ThermalSolver, EnvironmentState) {
    let mut solver = design_day_solver_with_opaque_surface_skin(Some(0.5), 0.8, 0.9, 0.001, 4);
    solver.set_ventilation_flow(0.05).unwrap();
    let mut env = design_day_env(21.0, 30.0, 17.0);
    env.time_res = chrono::TimeDelta::seconds(3600);
    solver.prepare_inputs(&PortSlots::default(), &env).unwrap();
    (solver, env)
}

/// A radiant port accumulator with the given radiant gain.
pub fn radiant_ports(radiant_w: f64) -> PortSlots {
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.add(
        0.0,
        radiant_w,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    PortSlots {
        thermal: vec![acc],
        ..Default::default()
    }
}

/// A convective port accumulator holding the zone air warm while the concrete
/// core cools toward the ground, establishing `T_slab < T_air`.
pub fn convective_ports(convective_w: f64) -> PortSlots {
    let mut acc = ThermalAccumulator::new(ZONE);
    acc.add(
        convective_w,
        0.0,
        0.0,
        hares_types::ThermalCategory::InternalGain,
    );
    PortSlots {
        thermal: vec![acc],
        ..Default::default()
    }
}

/// Warm the zone air above the slab core, then return the solver ready for the
/// measurement step.
pub fn warm_zone_above_slab(
    solver: &mut ThermalSolver,
    env: &EnvironmentState,
    dt_s: f64,
    warmup_gain_w: f64,
    steps: usize,
) {
    for _ in 0..steps {
        let _ = solver
            .resolve_new(
                &convective_ports(warmup_gain_w),
                env,
                Duration::from_secs_f64(dt_s),
            )
            .unwrap();
    }
}
