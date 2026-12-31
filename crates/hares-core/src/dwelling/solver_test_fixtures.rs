//! Shared programmatic building, boundary, and solver fixtures for the
//! dwelling assembly and profile-wiring unit tests.

use hares_input::hpxml::{Boundary, BoundaryType, Window, Zone, ZoneType};
use hares_types::ZoneId;

pub(super) fn weather_averages(
    avg_wind_m_s: f64,
    avg_ambient_c: f64,
    avg_ground_c: f64,
    wsf: Option<f64>,
) -> crate::dwelling::solver_builder::WeatherAverages {
    crate::dwelling::solver_builder::WeatherAverages {
        avg_wind_m_s,
        avg_ambient_c,
        avg_ground_c,
        wsf,
    }
}

pub(super) fn zone_identity(
    zone_type: &ZoneType,
) -> (
    hares_types::ZoneKey,
    hares_types::SpaceKind,
    hares_types::Conditioning,
) {
    match zone_type {
        ZoneType::Conditioned => (
            hares_types::ZoneKey::from("conditioned"),
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ),
        ZoneType::Attic => (
            hares_types::ZoneKey::from("attic"),
            hares_types::SpaceKind::Attic,
            hares_types::Conditioning::Unconditioned,
        ),
        ZoneType::Garage => (
            hares_types::ZoneKey::from("garage"),
            hares_types::SpaceKind::Garage,
            hares_types::Conditioning::Unconditioned,
        ),
        ZoneType::Foundation => (
            hares_types::ZoneKey::from("foundation"),
            hares_types::SpaceKind::Foundation,
            hares_types::Conditioning::Unconditioned,
        ),
        other => panic!("{other:?} is not a modelled zone type"),
    }
}

pub(super) fn zone_of_type(zone_type: ZoneType) -> Zone {
    let (key, kind, conditioning) = zone_identity(&zone_type);
    Zone {
        key,
        kind,
        conditioning,
        display_name: None,
        residual_partition_mass_area_m2: None,
        floor_area_m2: None,
        volume_m3: Some(100.0),
        attached_wall_ids: vec![],
        duct_systems: vec![],
        vented: false,
        ventilation_ach: None,
        ventilation_sla: None,
        height_m: None,
        hpxml_location: None,
        infiltration_weight: None,
        ventilation_flow_m3_s: None,
        ventilation_schedule_column: None,
        heating_setpoint_c: None,
        cooling_setpoint_c: None,
    }
}

pub(super) fn building_with_zones(zones: Vec<Zone>) -> hares_input::Building {
    hares_input::Building {
        site: hares_input::hpxml::Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: None,
            longitude_deg: None,
            utc_offset_h: None,
            dst_observed: None,
            dst_window: None,
        },
        zones,
        boundaries: vec![],
        windows: vec![],
        skylights: vec![],
        infiltration_ach50: None,
        infiltration_cfm50: None,
        infiltration_ach_natural: None,
        infiltration_cfm_natural: None,
        infiltration_ela_cm2: None,
        infiltration_constant_ach: Some(0.0),
        hvac_capacity_w: None,
        seer2: None,
        hspf2: None,
        water_heater_setpoint_c: None,
        heating_weekday_setpoints_c: None,
        heating_weekend_setpoints_c: None,
        cooling_weekday_setpoints_c: None,
        cooling_weekend_setpoints_c: None,
        battery_round_trip_efficiency: None,
        pv_tilt_deg: None,
        electric_panels: Vec::new(),
        conditioned_volume_m3: 400.0,
        ceiling_height_m: 2.5,
        infiltration_height_m: None,
        floors_above_grade: 1.0,
        has_flue_or_chimney: None,
        foundation_name: None,
        conditioned_foundation_merged: false,
        conditioned_garage_merged: false,
        residential_facility_type: Some("single-family detached".to_string()),
        temperature_capacitance_multiplier: 7.0,
        defrost_model_type: None,
        hvac_deadband_c: None,
        climate_zone_iecc: None,
        soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        soil_volumetric_heat_capacity_j_m3_k: None,
        unavailable_periods: Vec::new(),
        details_xml: hares_input::hpxml::building::XmlNode {
            name: "root".into(),
            attrs: Default::default(),
            text: String::new(),
            children: vec![],
        },
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
    }
}

/// One-hour simulation window at one-minute resolution: the assembly
/// tests' standard window.
pub(super) fn hourly_sim_config() -> hares_input::SimulationConfig {
    use chrono::TimeZone;

    hares_input::SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: chrono::FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .expect("timestamp"),
        duration: chrono::Duration::hours(1),
        time_res: chrono::Duration::minutes(1),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 128,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

pub(super) fn env_with_zone_temps(temps_c: &[f64]) -> hares_types::EnvironmentState {
    let mut env = crate::actor::testing::TestEnvBuilder::new().build();
    env.zones = temps_c
        .iter()
        .enumerate()
        .map(|(idx, &temperature_c)| hares_types::ZoneState {
            id: ZoneId(u16::try_from(idx + 1).unwrap()),
            temperature_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        })
        .collect();
    env
}

/// A programmatic massless dirt crawlspace floor slab, buried 0.6 m.
pub(super) fn dirt_floor_boundary() -> Boundary {
    Boundary {
        exterior_override: None,
        id: "crawlspace-floor".to_string(),
        boundary_type: BoundaryType::Slab,
        area_m2: 60.0,
        azimuth_deg: None,
        assembly_r_value_m2_k_w: None,
        r_value_layers_m2_k_w: Vec::new(),
        interior: hares_types::ZoneRef::modelled("foundation"),
        exterior: hares_types::ZoneRef::Ground,
        material_layers: Vec::new(),
        framing_factor: None,
        construction_type: None,
        finish_type: None,
        insulation_details: None,
        has_radiant_barrier: false,
        solar_absorptance: None,
        emittance: None,
        tilt_deg: Some(180.0),
        lut_boundary_name: None,
        partition_finish: None,
        conductive_door_link: None,
        floor_or_ceiling: None,
        perimeter_m: Some(32.0),
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: Some(0.6),
        slab_spec: Some(hares_input::hpxml::SlabThermalSpec {
            connected_space: None,
            burial_depth_m: 0.6,
            exposed_perimeter_m: 32.0,
            thickness_m: 0.0,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            perimeter_insulation_r_m2_k_w: 0.0,
            perimeter_insulation_depth_m: 0.0,
            under_slab_insulation_r_m2_k_w: 0.0,
            under_slab_insulation_width_m: 0.0,
            under_slab_insulation_spans_entire_slab: false,
            exterior_horizontal_insulation_r_m2_k_w: 0.0,
            exterior_horizontal_insulation_width_m: 0.0,
            wall_thickness_m: 0.30,
        }),
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
    }
}

/// A programmatic concrete slab in the conditioned zone: one concrete
/// capacitor coupled to the Kiva soil domain, with an interior RC node so
/// the StarMesh floating-surface map resolves.
pub(super) fn concrete_slab_boundary() -> Boundary {
    let mut slab = dirt_floor_boundary();
    slab.id = "conditioned-slab".to_string();
    slab.interior = hares_types::ZoneRef::modelled("conditioned");
    if let Some(spec) = slab.slab_spec.as_mut() {
        spec.thickness_m = 0.1016;
    }
    slab
}

/// The floating-surface Schur map the production builder must copy for
/// each eligible boundary, assembled independently over the same boundary
/// inputs the builder converts.
pub(super) fn reference_surface_schur_maps(
    building: &hares_input::Building,
    defaults: &hares_input::DefaultsStore,
    weather_avgs: &crate::dwelling::solver_builder::WeatherAverages,
) -> std::collections::HashMap<usize, hares_envelope::FloatingSurfaceSchurMap> {
    let conversion = crate::dwelling::envelope_lut::convert_building_boundaries(
        building,
        1,
        defaults,
        weather_avgs.avg_wind_m_s,
        weather_avgs.avg_ambient_c,
        weather_avgs.avg_ground_c,
        hares_input::LutFilterPolicy::RelaxAndWarn,
    )
    .expect("the reference conversion succeeds");
    let mut reference_inputs = conversion.inputs;
    crate::dwelling::conversions::apply_envelope_scales(
        building,
        &mut reference_inputs,
        &hares_input::EnvelopeScales::default(),
    );
    let zone_inputs = crate::dwelling::conversions::building_to_zone_inputs(building, 1);
    let zone_caps = hares_envelope::derive_zone_capacitances(
        &zone_inputs,
        hares_physics::air_properties::standard_pressure_pa(0.0),
    )
    .expect("the reference zone capacitances derive");
    let (reference_rc, _) = hares_envelope::assemble_building_rc(
        &reference_inputs,
        1,
        &zone_caps,
        hares_envelope::InteriorLwrMethod::StarMesh,
    )
    .expect("the reference RC network assembles");
    reference_rc.surface_schur_maps
}

/// Builds the default solvers for a one-zone building with the given
/// boundaries, through the production entry point.
pub(super) fn slab_bundle(
    building: &hares_input::Building,
    defaults: &hares_input::DefaultsStore,
    weather_avgs: &crate::dwelling::solver_builder::WeatherAverages,
) -> crate::dwelling::solver_builder::SolverBundle {
    slab_bundle_with_method(
        building,
        defaults,
        weather_avgs,
        hares_envelope::InteriorLwrMethod::StarMesh,
    )
}

pub(super) fn slab_bundle_with_method(
    building: &hares_input::Building,
    defaults: &hares_input::DefaultsStore,
    weather_avgs: &crate::dwelling::solver_builder::WeatherAverages,
    interior_lwr_method: hares_envelope::InteriorLwrMethod,
) -> crate::dwelling::solver_builder::SolverBundle {
    slab_bundle_with_method_and_profile(
        building,
        defaults,
        weather_avgs,
        interior_lwr_method,
        hares_input::PhysicsProfile::default(),
    )
}

pub(super) fn slab_bundle_with_method_and_profile(
    building: &hares_input::Building,
    defaults: &hares_input::DefaultsStore,
    weather_avgs: &crate::dwelling::solver_builder::WeatherAverages,
    interior_lwr_method: hares_envelope::InteriorLwrMethod,
    physics_profile: hares_input::PhysicsProfile,
) -> crate::dwelling::solver_builder::SolverBundle {
    let env = env_with_zone_temps(&[22.0]);
    let mut sim_config = hourly_sim_config();
    sim_config.physics_profile = physics_profile;
    let mut warnings = crate::dwelling::WarningLog::new();
    crate::dwelling::solver_builder::build_default_solvers(
        &env,
        &sim_config,
        crate::dwelling::solver_builder::SolverInputs {
            building,
            defaults,
            weather_avgs,
            daily_weather_history: &crate::dwelling::solver_builder::DailyWeatherHistory::default(),
            equipment_specs: &[],
            overrides: None,
            site_elevation_m: 0.0,
            envelope_scales: &hares_input::EnvelopeScales::default(),
            schedule_column_index: &std::collections::HashMap::new(),
            interior_lwr_method,
            natural_ventilation: None,
        },
        &mut warnings,
    )
    .expect("the slab dwelling assembles")
}

pub(super) fn test_material_layer(
    thickness_m: f64,
    conductivity_w_m_k: f64,
    density_kg_m3: f64,
    specific_heat_j_kg_k: f64,
) -> hares_input::hpxml::MaterialLayer {
    hares_input::hpxml::MaterialLayer {
        thickness_m,
        conductivity_w_m_k,
        density_kg_m3,
        specific_heat_j_kg_k,
    }
}

pub(super) fn test_indoor_zone(
    key: &str,
    conditioning: hares_types::Conditioning,
    floor_area_m2: f64,
    volume_m3: f64,
) -> Zone {
    Zone {
        key: hares_types::ZoneKey::from(key),
        kind: hares_types::SpaceKind::Indoor,
        conditioning,
        display_name: None,
        residual_partition_mass_area_m2: None,
        floor_area_m2: Some(floor_area_m2),
        volume_m3: Some(volume_m3),
        attached_wall_ids: Vec::new(),
        duct_systems: Vec::new(),
        vented: false,
        ventilation_ach: None,
        ventilation_sla: None,
        height_m: None,
        hpxml_location: None,
        infiltration_weight: None,
        ventilation_flow_m3_s: None,
        ventilation_schedule_column: None,
        heating_setpoint_c: None,
        cooling_setpoint_c: None,
    }
}

pub(super) fn test_boundary(
    id: &str,
    boundary_type: BoundaryType,
    area_m2: f64,
    interior: hares_types::ZoneRef,
    exterior: hares_types::ZoneRef,
) -> Boundary {
    Boundary {
        id: id.to_string(),
        boundary_type,
        area_m2,
        azimuth_deg: Some(180.0),
        assembly_r_value_m2_k_w: None,
        r_value_layers_m2_k_w: Vec::new(),
        interior,
        exterior,
        material_layers: Vec::new(),
        construction_type: None,
        finish_type: None,
        insulation_details: None,
        has_radiant_barrier: false,
        solar_absorptance: None,
        emittance: None,
        lut_boundary_name: None,
        partition_finish: None,
        conductive_door_link: None,
        exterior_override: None,
        floor_or_ceiling: None,
        tilt_deg: Some(90.0),
        framing_factor: None,
        perimeter_m: None,
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: None,
        slab_spec: None,
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
    }
}

pub(super) fn test_window(id: &str, attached_wall: &str) -> Window {
    Window {
        id: id.to_string(),
        area_m2: 3.0,
        azimuth_deg: Some(180.0),
        u_factor_w_m2_k: Some(1.8),
        shgc: Some(0.4),
        interior_shading_fraction: 1.0,
        winter_shading_fraction: 1.0,
        fraction_operable: 0.0,
        exterior_shading_summer: 1.0,
        exterior_shading_winter: 1.0,
        attached_to_wall_id: Some(attached_wall.to_string()),
        height: None,
        overhang: None,
    }
}

pub(super) fn symmetric_partition_layers() -> Vec<hares_input::hpxml::MaterialLayer> {
    vec![
        test_material_layer(0.0127, 0.16, 801.0, 840.0),
        test_material_layer(0.0889, 0.39, 83.0, 1200.0),
        test_material_layer(0.0127, 0.16, 801.0, 840.0),
    ]
}

/// Two indoor zones joined by one explicit three-layer partition, each
/// with an identical exterior wall and window. `swap` exchanges the zones'
/// identities and flips the partition endpoints and orientation; `solar`
/// adds diffuse irradiance on both windows.
pub(super) fn two_zone_partition_fixture(
    first_key: &str,
    first_conditioning: hares_types::Conditioning,
    second_key: &str,
    second_conditioning: hares_types::Conditioning,
    swap: bool,
    solar: bool,
) -> (hares_input::Building, hares_types::EnvironmentState) {
    use hares_types::{SpaceKind, ZoneRef};

    let first_zone = test_indoor_zone(first_key, first_conditioning, 50.0, 125.0);
    let second_zone = test_indoor_zone(second_key, second_conditioning, 50.0, 125.0);
    let zones = vec![first_zone, second_zone];

    let wall_layers = vec![test_material_layer(0.1, 0.5, 1000.0, 800.0)];
    let mut wall_a = test_boundary(
        &format!("wall_{first_key}"),
        BoundaryType::Wall,
        20.0,
        ZoneRef::modelled(first_key),
        ZoneRef::Outdoor,
    );
    wall_a.material_layers = wall_layers.clone();
    let mut wall_b = test_boundary(
        &format!("wall_{second_key}"),
        BoundaryType::Wall,
        20.0,
        ZoneRef::modelled(second_key),
        ZoneRef::Outdoor,
    );
    wall_b.material_layers = wall_layers;
    let (interior_key, exterior_key, tilt_deg, azimuth_deg) = if swap {
        (second_key, first_key, 120.0, 210.0)
    } else {
        (first_key, second_key, 60.0, 30.0)
    };
    let mut partition = test_boundary(
        "partition",
        BoundaryType::Wall,
        12.0,
        ZoneRef::modelled(interior_key),
        ZoneRef::modelled(exterior_key),
    );
    partition.tilt_deg = Some(tilt_deg);
    partition.azimuth_deg = Some(azimuth_deg);
    partition.material_layers = symmetric_partition_layers();
    let win_a = test_boundary(
        &format!("win_{first_key}"),
        BoundaryType::Window,
        3.0,
        ZoneRef::modelled(first_key),
        ZoneRef::Outdoor,
    );
    let win_b = test_boundary(
        &format!("win_{second_key}"),
        BoundaryType::Window,
        3.0,
        ZoneRef::modelled(second_key),
        ZoneRef::Outdoor,
    );

    let mut building = building_with_zones(zones);
    building.boundaries = vec![wall_a, wall_b, partition, win_a, win_b];
    building.windows = vec![
        test_window(&format!("win_{first_key}"), &format!("wall_{first_key}")),
        test_window(&format!("win_{second_key}"), &format!("wall_{second_key}")),
    ];
    assert_eq!(
        building
            .zones
            .iter()
            .filter(|z| z.kind == SpaceKind::Indoor)
            .count(),
        2
    );
    assert!(building.is_multi_zone());

    let mut env = env_with_zone_temps(&[20.0, 20.0]);
    env.weather.outdoor_temp_c = 5.0;
    env.weather.sky_temp_c = -5.0;
    env.weather.wind_speed_m_s = 0.0;
    env.weather.ground_temp_c = 10.0;
    if solar {
        env.weather.solar_irradiance = vec![
            hares_types::SurfaceIrradiance {
                surface_id: 3,
                direct_w_m2: 0.0,
                diffuse_w_m2: 300.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 1.0,
            },
            hares_types::SurfaceIrradiance {
                surface_id: 4,
                direct_w_m2: 0.0,
                diffuse_w_m2: 300.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 1.0,
            },
        ];
        env.weather.ghi_w_m2 = 300.0;
        env.weather.dhi_w_m2 = 300.0;
        env.weather.solar_altitude_deg = 30.0;
        env.weather.solar_azimuth_deg = 180.0;
    }
    (building, env)
}

pub(super) fn build_solvers_for(
    building: &hares_input::Building,
    env: &hares_types::EnvironmentState,
    method: hares_envelope::InteriorLwrMethod,
) -> (
    crate::dwelling::solver_builder::SolverBundle,
    crate::dwelling::WarningLog,
) {
    build_solvers_for_profile(
        building,
        env,
        method,
        hares_input::PhysicsProfile::default(),
    )
}

pub(super) fn build_solvers_for_profile(
    building: &hares_input::Building,
    env: &hares_types::EnvironmentState,
    method: hares_envelope::InteriorLwrMethod,
    physics_profile: hares_input::PhysicsProfile,
) -> (
    crate::dwelling::solver_builder::SolverBundle,
    crate::dwelling::WarningLog,
) {
    let weather_avgs = crate::dwelling::solver_builder::WeatherAverages {
        avg_wind_m_s: 2.0,
        avg_ambient_c: 10.0,
        avg_ground_c: 10.0,
        wsf: None,
    };
    let defaults = hares_input::DefaultsStore::empty();
    let mut warnings = crate::dwelling::WarningLog::new();
    let mut sim_config = hourly_sim_config();
    sim_config.physics_profile = physics_profile;
    let bundle = crate::dwelling::solver_builder::build_default_solvers(
        env,
        &sim_config,
        crate::dwelling::solver_builder::SolverInputs {
            building,
            defaults: &defaults,
            weather_avgs: &weather_avgs,
            daily_weather_history: &crate::dwelling::solver_builder::DailyWeatherHistory::default(),
            equipment_specs: &[],
            overrides: None,
            natural_ventilation: None,
            site_elevation_m: 0.0,
            envelope_scales: &hares_input::EnvelopeScales::default(),
            schedule_column_index: &std::collections::HashMap::new(),
            interior_lwr_method: method,
        },
        &mut warnings,
    )
    .expect("the multi-zone fixture assembles");
    (bundle, warnings)
}

pub(super) fn zone_id_by_key(
    building: &hares_input::Building,
) -> std::collections::HashMap<String, ZoneId> {
    building
        .zones
        .iter()
        .enumerate()
        .map(|(idx, zone)| (zone.key.0.clone(), ZoneId(u16::try_from(idx + 1).unwrap())))
        .collect()
}

pub(super) fn step_with_zone_heat(
    bundle: &mut crate::dwelling::solver_builder::SolverBundle,
    env: &mut hares_types::EnvironmentState,
    zone_id: ZoneId,
    sensible_gain_w: f64,
) {
    let mut ports = hares_types::PortSlots {
        thermal: env
            .zones
            .iter()
            .map(|zone| hares_types::ThermalAccumulator::new(zone.id))
            .collect(),
        ..Default::default()
    };
    let acc = ports
        .thermal
        .iter_mut()
        .find(|acc| acc.zone == zone_id)
        .expect("the gaining zone has a thermal port");
    acc.sensible_gain_w = sensible_gain_w;
    bundle
        .thermal
        .prepare_inputs(&ports, env)
        .expect("the step prepares");
    let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
    bundle
        .thermal
        .integrate(&ports, env, &mut out)
        .expect("the step integrates");
    crate::dwelling::conversions::apply_thermal_update_to_zones(env, &out);
}

pub(super) fn temperatures_by_key(
    building: &hares_input::Building,
    bundle: &crate::dwelling::solver_builder::SolverBundle,
) -> std::collections::HashMap<String, f64> {
    let ids = zone_id_by_key(building);
    let temps: std::collections::HashMap<ZoneId, f64> =
        bundle.thermal.zone_temperatures_c().into_iter().collect();
    ids.into_iter().map(|(key, id)| (key, temps[&id])).collect()
}

pub(super) fn partition_face_surface_temps_by_key(
    building: &hares_input::Building,
    bundle: &crate::dwelling::solver_builder::SolverBundle,
) -> std::collections::HashMap<String, f64> {
    use hares_envelope::thermal_solver::{BoundaryCategory, BoundaryDiagnosticInfo};
    let ids = zone_id_by_key(building);
    let id_to_key: std::collections::HashMap<ZoneId, String> =
        ids.iter().map(|(k, id)| (*id, k.clone())).collect();
    let temps: std::collections::HashMap<ZoneId, f64> =
        bundle.thermal.zone_temperatures_c().into_iter().collect();
    let x = bundle.thermal.state_vector();
    let mut out = std::collections::HashMap::new();
    for diag in &bundle.thermal.config().boundary_diagnostics {
        if let BoundaryDiagnosticInfo::RCNode {
            inner_state_index,
            zone_id,
            radiation_frac,
            category: BoundaryCategory::InterzonePartition,
            ..
        } = diag
        {
            let t_zone = temps[zone_id];
            let t_surface =
                radiation_frac * x[*inner_state_index] + (1.0 - radiation_frac) * t_zone;
            out.insert(id_to_key[zone_id].clone(), t_surface);
        }
    }
    out
}

pub(super) fn partition_diagnostics_by_key(
    building: &hares_input::Building,
    bundle: &crate::dwelling::solver_builder::SolverBundle,
) -> std::collections::HashMap<String, (f64, f64)> {
    use hares_envelope::thermal_solver::{BoundaryCategory, BoundaryDiagnosticInfo};
    let ids = zone_id_by_key(building);
    let id_to_key: std::collections::HashMap<ZoneId, String> =
        ids.iter().map(|(k, id)| (*id, k.clone())).collect();
    let mut out = std::collections::HashMap::new();
    for diag in &bundle.thermal.config().boundary_diagnostics {
        if let BoundaryDiagnosticInfo::RCNode {
            zone_id,
            tilt_deg,
            radiation_frac,
            category: BoundaryCategory::InterzonePartition,
            ..
        } = diag
        {
            out.insert(id_to_key[zone_id].clone(), (*tilt_deg, *radiation_frac));
        }
    }
    out
}

pub(super) fn lwr_by_key(
    building: &hares_input::Building,
    bundle: &crate::dwelling::solver_builder::SolverBundle,
) -> std::collections::HashMap<String, f64> {
    let ids = zone_id_by_key(building);
    let mut out = std::collections::HashMap::new();
    for (key, zone_id) in ids {
        let value = bundle
            .thermal
            .component_gains()
            .interior_lwr_by_zone
            .iter()
            .find(|(id, _)| *id == zone_id)
            .map_or(0.0, |(_, value)| *value);
        out.insert(key, value);
    }
    out
}
