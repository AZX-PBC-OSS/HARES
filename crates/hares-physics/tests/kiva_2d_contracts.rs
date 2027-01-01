//! Fail-closed validation, deterministic state export/restore, mesh geometry,
//! and memory-budget contracts for the compact 2D Kiva ground domain.

mod kiva_2d_support;

use hares_physics::ground::SlabEdgeInsulation;
use hares_physics::kiva_2d::{
    DEFAULT_GRADE_SOLAR_ABSORPTANCE, DEFAULT_GRADE_SURFACE_ROUGHNESS_M,
    DEFAULT_GRADE_THERMAL_EMISSIVITY, FoundationFace, FoundationFaceBoundary, GradeForcing,
    GradeProperties, GroundDomain2D, GroundDomain2DConfig, GroundDomainState, Kiva2DError,
    MeshConfig,
};
use kiva_2d_support::*;

#[test]
fn rejects_invalid_geometry_soil_grade_mesh_and_insulation_inputs() {
    let base = slab_config(140.0, 50.0);
    let mut cases: Vec<(&str, GroundDomain2DConfig)> = Vec::new();
    let mut push = |label: &'static str, mutate: fn(&mut GroundDomain2DConfig)| {
        let mut config = base;
        mutate(&mut config);
        cases.push((label, config));
    };
    push("area_m2", |c| c.area_m2 = 0.0);
    push("area_m2", |c| c.area_m2 = f64::NAN);
    push("exposed_perimeter_m", |c| c.exposed_perimeter_m = 0.0);
    push("exposed_perimeter_m", |c| {
        c.exposed_perimeter_m = f64::INFINITY;
    });
    push("below_grade_depth_m", |c| c.below_grade_depth_m = -0.1);
    push("below_grade_depth_m", |c| {
        c.below_grade_depth_m = 40.0;
    });
    push("soil_conductivity_w_m_k", |c| {
        c.soil_conductivity_w_m_k = 0.0;
    });
    push("soil_conductivity_w_m_k", |c| {
        c.soil_conductivity_w_m_k = f64::NAN;
    });
    push("soil_diffusivity_m2_per_day", |c| {
        c.soil_diffusivity_m2_per_day = -0.01;
    });
    push("soil_volumetric_heat_capacity_j_m3_k", |c| {
        c.soil_volumetric_heat_capacity_j_m3_k = Some(0.0);
    });
    push("soil_volumetric_heat_capacity_j_m3_k", |c| {
        c.soil_volumetric_heat_capacity_j_m3_k = Some(f64::NAN);
    });
    push("grade.solar_absorptance", |c| {
        c.grade.solar_absorptance = 1.2;
    });
    push("grade.thermal_emissivity", |c| {
        c.grade.thermal_emissivity = -0.1;
    });
    push("grade.surface_roughness_m", |c| {
        c.grade.surface_roughness_m = -0.03;
    });
    push("mesh.minimum_cell_size_m", |c| {
        c.mesh.minimum_cell_size_m = 0.0;
    });
    push("mesh.x_growth_ratio", |c| c.mesh.x_growth_ratio = 0.5);
    push("mesh.x_growth_ratio", |c| c.mesh.x_growth_ratio = 3.5);
    push("mesh.z_growth_ratio", |c| {
        c.mesh.z_growth_ratio = f64::NAN;
    });
    push("whole_slab_r_m2_k_w", |c| {
        c.insulation.whole_slab_r_m2_k_w = -1.0;
    });
    push("basement_wall_r_m2_k_w", |c| {
        c.insulation.basement_wall_r_m2_k_w = f64::INFINITY;
    });
    push("vertical_edge_insulation.extent_m", |c| {
        c.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
            extent_m: 0.0,
            r_m2_k_w: 1.0,
        });
    });
    push("horizontal_edge_insulation.r_m2_k_w", |c| {
        c.insulation.horizontal_edge_insulation = Some(SlabEdgeInsulation {
            extent_m: 1.0,
            r_m2_k_w: -0.5,
        });
    });
    push("initial_temperature_c", |c| {
        c.initial_temperature_c = -300.0;
    });

    for (field, config) in cases {
        let error = GroundDomain2D::new(&config).expect_err("invalid config must fail closed");
        assert!(
            error.to_string().contains(field),
            "expected error for {field}, got {error}"
        );
    }

    let mut combined = base;
    combined.insulation.horizontal_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.0,
        r_m2_k_w: 1.0,
    });
    combined.insulation.under_slab_horizontal_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.0,
        r_m2_k_w: 1.0,
    });
    let error = GroundDomain2D::new(&combined).expect_err("combined horizontal insulation fails");
    assert!(matches!(
        error,
        Kiva2DError::UnsupportedCombinedHorizontalInsulation
    ));
}

#[test]
fn rejects_invalid_forcing_timestep_and_face_boundaries_without_mutating_state() {
    let config = slab_config(140.0, 50.0);
    let mut domain = GroundDomain2D::new(&config).expect("valid domain");
    let initial_state = domain.export_state();
    let base_forcing = grade_forcing(5.0, 200.0, 2.0);

    for (label, forcing) in [
        (
            "outdoor NaN",
            GradeForcing {
                outdoor_air_temp_c: f64::NAN,
                ..base_forcing
            },
        ),
        (
            "sky Inf",
            GradeForcing {
                sky_temp_c: f64::INFINITY,
                ..base_forcing
            },
        ),
        (
            "solar negative",
            GradeForcing {
                global_horizontal_solar_w_m2: -1.0,
                ..base_forcing
            },
        ),
        (
            "solar NaN",
            GradeForcing {
                global_horizontal_solar_w_m2: f64::NAN,
                ..base_forcing
            },
        ),
        (
            "wind negative",
            GradeForcing {
                local_wind_speed_m_s: -0.1,
                ..base_forcing
            },
        ),
        (
            "outdoor absolute zero",
            GradeForcing {
                outdoor_air_temp_c: -274.0,
                ..base_forcing
            },
        ),
    ] {
        let error = domain
            .advance(3_600.0, &forcing)
            .expect_err("invalid forcing must fail closed");
        assert!(
            error.to_string().contains("forcing.") || error.to_string().contains("absolute zero"),
            "{label}: unexpected error {error}"
        );
        assert_eq!(domain.export_state(), initial_state, "{label}");
    }

    for dt_s in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let error = domain
            .advance(dt_s, &base_forcing)
            .expect_err("invalid dt must fail closed");
        assert!(
            error.to_string().contains("dt_s"),
            "unexpected error {error}"
        );
        assert_eq!(domain.export_state(), initial_state);
    }

    for (error, fragment) in [
        (
            domain
                .set_face_flux_w(FoundationFace::Floor, f64::NAN)
                .expect_err("NaN flux rejected"),
            "face.heat_flow_w",
        ),
        (
            domain
                .set_face_temperature_boundary(FoundationFace::Floor, f64::NAN, 0.17)
                .expect_err("NaN temperature rejected"),
            "face.temperature_c",
        ),
        (
            domain
                .set_face_temperature_boundary(FoundationFace::Floor, 20.0, -0.1)
                .expect_err("negative surface resistance rejected"),
            "face.surface_resistance_m2_k_w",
        ),
        (
            domain
                .set_face_flux_w(FoundationFace::Wall, 10.0)
                .expect_err("slab has no wall face"),
            "wall face",
        ),
    ] {
        assert!(
            error.to_string().contains(fragment),
            "expected {fragment} in {error}"
        );
        assert_eq!(domain.export_state(), initial_state);
    }
    assert!(matches!(
        domain.face_boundary(FoundationFace::Wall),
        Err(Kiva2DError::WallFaceAbsent)
    ));
    assert!(matches!(
        domain.face_temperature_c(FoundationFace::Wall),
        Err(Kiva2DError::WallFaceAbsent)
    ));
    assert!(matches!(
        domain.face_heat_flow_w(FoundationFace::Wall),
        Err(Kiva2DError::WallFaceAbsent)
    ));
    assert!(matches!(
        domain.face_cell_temperature_c(FoundationFace::Wall),
        Err(Kiva2DError::WallFaceAbsent)
    ));
    assert!(matches!(
        domain.face_flux_conductance_w_k(FoundationFace::Wall),
        Err(Kiva2DError::WallFaceAbsent)
    ));
}

fn assert_domain_state_bitwise_eq(
    actual: &GroundDomainState,
    expected: &GroundDomainState,
    label: &str,
) {
    let actual_cells: Vec<u64> = actual
        .cell_temperatures_c
        .iter()
        .map(|value| value.to_bits())
        .collect();
    let expected_cells: Vec<u64> = expected
        .cell_temperatures_c
        .iter()
        .map(|value| value.to_bits())
        .collect();
    assert_eq!(actual_cells, expected_cells, "{label}: cells");
    let actual_faces: Vec<u64> = actual
        .pending_interface_temperatures_c
        .iter()
        .map(|value| value.to_bits())
        .collect();
    let expected_faces: Vec<u64> = expected
        .pending_interface_temperatures_c
        .iter()
        .map(|value| value.to_bits())
        .collect();
    assert_eq!(actual_faces, expected_faces, "{label}: pending interfaces");
}

#[test]
fn prepared_and_committed_advance_matches_advance_bitwise() {
    let forcing = grade_forcing(7.0, 250.0, 3.0);
    let cases = [
        ("slab", slab_config(140.0, 50.0), 420.0, None),
        (
            "basement",
            basement_config(140.0, 50.0, 2.4),
            360.0,
            Some(-85.0),
        ),
    ];
    for (label, config, floor_flux_w, wall_flux_w) in cases {
        let mut direct = GroundDomain2D::new(&config).expect("valid direct domain");
        direct
            .set_face_flux_w(FoundationFace::Floor, floor_flux_w)
            .expect("direct floor flux");
        if let Some(wall_flux_w) = wall_flux_w {
            direct
                .set_face_flux_w(FoundationFace::Wall, wall_flux_w)
                .expect("direct wall flux");
        }
        let direct_outcome = direct.advance(1_800.0, &forcing).expect("direct advance");

        let mut staged = GroundDomain2D::new(&config).expect("valid staged domain");
        let before_state = staged.export_state();
        let before_floor = staged
            .face_boundary(FoundationFace::Floor)
            .expect("floor boundary");
        let before_wall = staged.face_boundary(FoundationFace::Wall).ok();
        let prepared = staged
            .prepare_advance(1_800.0, Some(floor_flux_w), wall_flux_w, &forcing)
            .expect("prepared advance");
        assert_eq!(
            staged.export_state(),
            before_state,
            "{label}: preparation must leave committed state unchanged"
        );
        assert_eq!(
            staged
                .face_boundary(FoundationFace::Floor)
                .expect("floor boundary"),
            before_floor,
            "{label}: preparation must not publish the staged floor flux"
        );
        assert_eq!(
            staged.face_boundary(FoundationFace::Wall).ok(),
            before_wall,
            "{label}: preparation must not publish the staged wall flux"
        );

        let staged_outcome = staged.commit_advance(prepared);
        assert_eq!(
            staged_outcome.net_boundary_energy_j.to_bits(),
            direct_outcome.net_boundary_energy_j.to_bits(),
            "{label}: composed outcome must match advance bitwise"
        );
        assert_domain_state_bitwise_eq(&staged.export_state(), &direct.export_state(), label);
        assert_eq!(
            staged
                .face_boundary(FoundationFace::Floor)
                .expect("floor boundary"),
            direct
                .face_boundary(FoundationFace::Floor)
                .expect("floor boundary"),
            "{label}: committed floor boundary must match advance"
        );
        assert_eq!(
            staged.face_boundary(FoundationFace::Wall).ok(),
            direct.face_boundary(FoundationFace::Wall).ok(),
            "{label}: committed wall boundary must match advance"
        );
    }
}

#[test]
fn prepared_advance_without_flux_overrides_matches_advance_with_current_boundaries() {
    let forcing = grade_forcing(7.0, 250.0, 3.0);
    let config = basement_config(140.0, 50.0, 2.4);
    let mut direct = basement_with_boundaries(&config, 21.0, 0.17, 0.13);
    let direct_outcome = direct.advance(1_800.0, &forcing).expect("direct advance");

    let mut staged = basement_with_boundaries(&config, 21.0, 0.17, 0.13);
    let prepared = staged
        .prepare_advance(1_800.0, None, None, &forcing)
        .expect("prepared advance");
    let staged_outcome = staged.commit_advance(prepared);

    assert_eq!(
        staged_outcome.net_boundary_energy_j.to_bits(),
        direct_outcome.net_boundary_energy_j.to_bits(),
        "composed outcome must match advance bitwise"
    );
    assert_domain_state_bitwise_eq(&staged.export_state(), &direct.export_state(), "basement");
    assert_eq!(
        staged
            .face_boundary(FoundationFace::Floor)
            .expect("floor boundary"),
        direct
            .face_boundary(FoundationFace::Floor)
            .expect("floor boundary"),
        "kept floor temperature boundary must match advance"
    );
    assert_eq!(
        staged
            .face_boundary(FoundationFace::Wall)
            .expect("wall boundary"),
        direct
            .face_boundary(FoundationFace::Wall)
            .expect("wall boundary"),
        "kept wall temperature boundary must match advance"
    );
}

#[test]
fn prepared_advance_retains_its_grade_forcing_until_commit() {
    let config = slab_config(140.0, 50.0);
    let first_forcing = grade_forcing(7.0, 250.0, 3.0);
    let second_forcing = grade_forcing(-5.0, 0.0, 0.0);

    let mut direct = GroundDomain2D::new(&config).expect("valid direct domain");
    direct
        .set_face_flux_w(FoundationFace::Floor, 420.0)
        .expect("direct floor flux");
    let direct_outcome = direct
        .advance(1_800.0, &first_forcing)
        .expect("direct advance");

    let mut staged = GroundDomain2D::new(&config).expect("valid staged domain");
    let first = staged
        .prepare_advance(1_800.0, Some(420.0), None, &first_forcing)
        .expect("first preparation");
    let _second = staged
        .prepare_advance(1_800.0, Some(420.0), None, &second_forcing)
        .expect("second preparation");
    let staged_outcome = staged.commit_advance(first);

    assert_eq!(
        staged_outcome.net_boundary_energy_j.to_bits(),
        direct_outcome.net_boundary_energy_j.to_bits(),
        "a later preparation must not replace the first token's grade forcing"
    );
    assert_domain_state_bitwise_eq(
        &staged.export_state(),
        &direct.export_state(),
        "first prepared forcing",
    );
}

#[test]
fn failed_prepare_advance_leaves_committed_state_and_boundaries_unchanged() {
    let forcing = grade_forcing(7.0, 250.0, 3.0);
    let config = basement_config(140.0, 50.0, 2.4);
    let mut domain = GroundDomain2D::new(&config).expect("valid domain");
    domain
        .set_face_flux_w(FoundationFace::Floor, 400.0)
        .expect("floor flux");
    domain
        .set_face_flux_w(FoundationFace::Wall, -75.0)
        .expect("wall flux");
    domain.advance(900.0, &forcing).expect("warmup step");
    let before_state = domain.export_state();
    let before_floor = domain
        .face_boundary(FoundationFace::Floor)
        .expect("floor boundary");
    let before_wall = domain
        .face_boundary(FoundationFace::Wall)
        .expect("wall boundary");
    let assert_unchanged = |domain: &GroundDomain2D, label: &str| {
        assert_domain_state_bitwise_eq(&domain.export_state(), &before_state, label);
        assert_eq!(
            domain
                .face_boundary(FoundationFace::Floor)
                .expect("floor boundary"),
            before_floor,
            "{label}: floor boundary changed"
        );
        assert_eq!(
            domain
                .face_boundary(FoundationFace::Wall)
                .expect("wall boundary"),
            before_wall,
            "{label}: wall boundary changed"
        );
    };

    let bad_forcing = GradeForcing {
        outdoor_air_temp_c: f64::NAN,
        ..forcing
    };
    for (label, dt_s, floor_flux_w, wall_flux_w, forcing, expected) in [
        ("invalid dt", 0.0, Some(10.0), Some(5.0), forcing, "dt_s"),
        (
            "invalid forcing",
            900.0,
            Some(10.0),
            Some(5.0),
            bad_forcing,
            "forcing.outdoor_air_temp_c",
        ),
        (
            "invalid floor flux",
            900.0,
            Some(f64::NAN),
            Some(5.0),
            forcing,
            "face.heat_flow_w",
        ),
        (
            "invalid wall flux",
            900.0,
            Some(10.0),
            Some(f64::INFINITY),
            forcing,
            "face.heat_flow_w",
        ),
    ] {
        let error = domain
            .prepare_advance(dt_s, floor_flux_w, wall_flux_w, &forcing)
            .expect_err("invalid preparation must fail closed");
        assert!(
            error.to_string().contains(expected),
            "{label}: unexpected error {error}"
        );
        assert_unchanged(&domain, label);
    }

    let mut slab = GroundDomain2D::new(&slab_config(140.0, 50.0)).expect("valid slab");
    let slab_before = slab.export_state();
    let slab_floor_before = slab
        .face_boundary(FoundationFace::Floor)
        .expect("slab floor boundary");
    let error = slab
        .prepare_advance(900.0, Some(10.0), Some(5.0), &forcing)
        .expect_err("a slab has no wall face to stage a wall flux on");
    assert!(error.to_string().contains("wall face"), "{error}");
    assert_domain_state_bitwise_eq(&slab.export_state(), &slab_before, "absent wall face");
    assert_eq!(
        slab.face_boundary(FoundationFace::Floor)
            .expect("slab floor boundary"),
        slab_floor_before,
        "absent wall face failure must leave the floor boundary unchanged"
    );

    let footprint_before_discard = domain.memory_footprint_bytes();
    let discarded = domain
        .prepare_advance(900.0, Some(350.0), Some(-60.0), &forcing)
        .expect("discardable preparation");
    assert!(
        domain.memory_footprint_bytes() < footprint_before_discard,
        "precondition: the prepared token moves the grade-scratch buffers out of the domain"
    );
    domain.discard_advance(discarded);
    assert_unchanged(&domain, "discarded preparation");
    assert_eq!(
        domain.memory_footprint_bytes(),
        footprint_before_discard,
        "discarding a prepared advance must return its grade-scratch buffers to the domain"
    );

    let mut reference = domain.clone();
    reference
        .set_face_flux_w(FoundationFace::Floor, 350.0)
        .expect("reference floor flux");
    reference
        .set_face_flux_w(FoundationFace::Wall, -60.0)
        .expect("reference wall flux");
    let reference_outcome = reference
        .advance(900.0, &forcing)
        .expect("reference advance");
    let prepared = domain
        .prepare_advance(900.0, Some(350.0), Some(-60.0), &forcing)
        .expect("valid retry preparation");
    let retry_outcome = domain.commit_advance(prepared);
    assert_eq!(
        retry_outcome.net_boundary_energy_j.to_bits(),
        reference_outcome.net_boundary_energy_j.to_bits(),
        "retry after failed preparation must match an uninterrupted step bitwise"
    );
    assert_domain_state_bitwise_eq(
        &domain.export_state(),
        &reference.export_state(),
        "retry after failed preparation",
    );
}

#[test]
fn export_and_restore_round_trip_is_deterministic_and_atomic() {
    let config = slab_config(140.0, 50.0);
    let forcing = grade_forcing(6.0, 250.0, 3.0);
    let mut source = GroundDomain2D::new(&config).expect("valid source");
    source
        .set_face_flux_w(FoundationFace::Floor, 400.0)
        .expect("flux boundary");
    for _ in 0..5 {
        source.advance(3_600.0, &forcing).expect("source step");
    }
    let state = source.export_state();
    assert_eq!(state.cell_temperatures_c.len(), source.active_cell_count());
    assert_eq!(state.pending_interface_temperatures_c.len(), 1);

    let mut restored = GroundDomain2D::new(&config).expect("valid restored");
    restored
        .set_face_flux_w(FoundationFace::Floor, 400.0)
        .expect("restored flux boundary");
    restored.restore_state(&state).expect("valid restore");
    assert_eq!(restored.export_state(), state);

    for _ in 0..3 {
        source.advance(1_800.0, &forcing).expect("source resumed");
        restored
            .advance(1_800.0, &forcing)
            .expect("restored resumed");
        assert_eq!(
            restored.export_state(),
            source.export_state(),
            "restored trajectory must be bitwise identical"
        );
    }

    let live_before = restored.export_state();
    let mut wrong_cells = live_before.clone();
    wrong_cells.cell_temperatures_c.pop();
    assert!(matches!(
        restored.restore_state(&wrong_cells),
        Err(Kiva2DError::CellTemperatureCountMismatch { .. })
    ));
    assert_eq!(restored.export_state(), live_before);

    let mut wrong_faces = live_before.clone();
    wrong_faces.pending_interface_temperatures_c.push(1.0);
    assert!(matches!(
        restored.restore_state(&wrong_faces),
        Err(Kiva2DError::PendingInterfaceCountMismatch { .. })
    ));
    assert_eq!(restored.export_state(), live_before);

    let mut nan_cell = live_before.clone();
    let cell_index = 3;
    nan_cell.cell_temperatures_c[cell_index] = f64::NAN;
    assert!(matches!(
        restored.restore_state(&nan_cell),
        Err(Kiva2DError::NonFiniteCellTemperature { index, .. }) if index == cell_index
    ));
    assert_eq!(restored.export_state(), live_before);

    let mut inf_pending = live_before.clone();
    inf_pending.pending_interface_temperatures_c[0] = f64::INFINITY;
    assert!(matches!(
        restored.restore_state(&inf_pending),
        Err(Kiva2DError::NonFinitePendingInterfaceTemperature { index: 0, .. })
    ));
    assert_eq!(restored.export_state(), live_before);

    // Basement face ordering and pending vector length.
    let basement = basement_config(140.0, 50.0, 2.4);
    let mut basement_domain = GroundDomain2D::new(&basement).expect("valid basement");
    assert_eq!(basement_domain.face_count(), 2);
    let basement_state = basement_domain.export_state();
    assert_eq!(basement_state.pending_interface_temperatures_c.len(), 2);
    basement_domain
        .restore_state(&basement_state)
        .expect("basement state round trip");
    let mut slab_to_basement = basement_state;
    slab_to_basement.pending_interface_temperatures_c.pop();
    assert!(matches!(
        basement_domain.restore_state(&slab_to_basement),
        Err(Kiva2DError::PendingInterfaceCountMismatch {
            expected: 2,
            actual: 1
        })
    ));

    let a = GroundDomain2D::new(&config).expect("deterministic A");
    let b = GroundDomain2D::new(&config).expect("deterministic B");
    assert_eq!(a.export_state(), b.export_state());
}

#[test]
fn flux_face_reconstruction_matches_cell_temperature_and_face_conductance() {
    let mut slab = slab_config(140.0, 50.0);
    slab.insulation.whole_slab_r_m2_k_w = 0.4;
    slab.insulation.under_slab_horizontal_insulation = Some(SlabEdgeInsulation {
        extent_m: 0.8,
        r_m2_k_w: 0.7,
    });
    let mut slab_domain = GroundDomain2D::new(&slab).expect("valid insulated slab");
    let slab_flux_w = 420.0;
    slab_domain
        .set_face_flux_w(FoundationFace::Floor, slab_flux_w)
        .expect("slab flux");
    slab_domain
        .advance(1_800.0, &grade_forcing(7.0, 250.0, 3.0))
        .expect("slab step");
    let slab_t_cell = slab_domain
        .face_cell_temperature_c(FoundationFace::Floor)
        .expect("slab cell temperature");
    let slab_conductance = slab_domain
        .face_flux_conductance_w_k(FoundationFace::Floor)
        .expect("slab face conductance");
    let slab_t_face = slab_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("slab face temperature");
    assert_close(
        slab_t_face,
        slab_t_cell + slab_flux_w / slab_conductance,
        1.0e-10,
        "slab flux face temperature reconstruction",
    );

    let basement = basement_config(140.0, 50.0, 2.4);
    let mut basement_domain = GroundDomain2D::new(&basement).expect("valid basement");
    let wall_flux_w = -65.0;
    basement_domain
        .set_face_flux_w(FoundationFace::Wall, wall_flux_w)
        .expect("wall flux");
    basement_domain
        .advance(1_800.0, &grade_forcing(7.0, 250.0, 3.0))
        .expect("basement step");
    let wall_t_cell = basement_domain
        .face_cell_temperature_c(FoundationFace::Wall)
        .expect("wall cell temperature");
    let wall_conductance = basement_domain
        .face_flux_conductance_w_k(FoundationFace::Wall)
        .expect("wall face conductance");
    let wall_t_face = basement_domain
        .face_temperature_c(FoundationFace::Wall)
        .expect("wall face temperature");
    assert_close(
        wall_t_face,
        wall_t_cell + wall_flux_w / wall_conductance,
        1.0e-10,
        "wall flux face temperature reconstruction",
    );
}

#[test]
fn default_domains_meet_mesh_geometry_and_memory_budget_contracts() {
    assert_eq!(
        GradeProperties::default(),
        GradeProperties {
            solar_absorptance: DEFAULT_GRADE_SOLAR_ABSORPTANCE,
            thermal_emissivity: DEFAULT_GRADE_THERMAL_EMISSIVITY,
            surface_roughness_m: DEFAULT_GRADE_SURFACE_ROUGHNESS_M,
        }
    );
    let cases = [
        (slab_config(140.0, 50.0), 1usize),
        (basement_config(140.0, 50.0, 2.4), 2usize),
    ];
    for (config, expected_faces) in cases {
        let domain = GroundDomain2D::new(&config).expect("valid default domain");
        assert_eq!(domain.face_count(), expected_faces);
        assert!(
            (112..=200).contains(&domain.active_cell_count()),
            "active cell count {} should be roughly 112-200",
            domain.active_cell_count()
        );
        assert!(
            domain.memory_footprint_bytes() <= 8 * 1024,
            "memory footprint {} exceeds 8 KiB",
            domain.memory_footprint_bytes()
        );
        assert_close(
            domain.characteristic_length_m(),
            config.area_m2 / config.exposed_perimeter_m,
            1.0e-12,
            "characteristic length",
        );
        let x_widths = domain.x_cell_widths_m();
        let z_depths = domain.z_cell_depths_m();
        assert_close(
            x_widths.iter().sum::<f64>(),
            domain.characteristic_length_m() + 40.0,
            1.0e-9,
            "horizontal domain extent",
        );
        assert_close(
            z_depths.iter().sum::<f64>(),
            40.0,
            1.0e-9,
            "vertical domain extent",
        );
        for width in x_widths.iter().chain(z_depths.iter()) {
            assert!(
                *width >= 0.2 - 1.0e-12,
                "cell width {width} below 0.2 m minimum"
            );
        }
        for pair in x_widths.windows(2).chain(z_depths.windows(2)) {
            let larger = pair[0].max(pair[1]);
            let smaller = pair[0].min(pair[1]);
            assert!(
                larger / smaller <= 3.0 + 1.0e-9,
                "adjacent cell ratio {} exceeds 3.0",
                larger / smaller
            );
        }
        assert_close(
            domain.volumetric_heat_capacity_j_m3_k(),
            SOIL_K_W_M_K * 86_400.0 / SOIL_DIFFUSIVITY_M2_DAY,
            1.0e-9,
            "default volumetric heat capacity",
        );
        let boundary = FoundationFaceBoundary::Flux { heat_flow_w: 0.0 };
        assert_eq!(
            domain
                .face_boundary(FoundationFace::Floor)
                .expect("floor boundary"),
            boundary
        );
        let state = domain.export_state();
        assert_eq!(state.cell_temperatures_c.len(), domain.active_cell_count());
        assert_eq!(state.pending_interface_temperatures_c.len(), expected_faces);
    }
}

#[test]
fn ground_domain_state_json_uses_compact_little_endian_base64_and_fails_closed() {
    let state = GroundDomainState {
        cell_temperatures_c: vec![
            -0.0,
            0.0,
            20.5,
            -12.25,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
        ],
        pending_interface_temperatures_c: vec![18.75, -0.0],
    };

    // Human-readable JSON encodes each f64 bit pattern as 8 little-endian bytes
    // in padded standard base64 rather than a decimal JSON number array.
    let expected_cells_b64 =
        "AAAAAAAAAIAAAAAAAAAAAAAAAAAAgDRAAAAAAACAKMAAAAAAAAAQAP///////+9/////////7/8=";
    let expected_pending_b64 = "AAAAAADAMkAAAAAAAAAAgA==";

    let value = serde_json::to_value(&state).expect("finite GroundDomainState encodes to Value");
    assert_eq!(
        value["cell_temperatures_c"].as_str(),
        Some(expected_cells_b64),
        "cell_temperatures_c must serialize as compact little-endian base64 in JSON, got {}",
        value["cell_temperatures_c"]
    );
    assert_eq!(
        value["pending_interface_temperatures_c"].as_str(),
        Some(expected_pending_b64),
        "pending_interface_temperatures_c must serialize as compact little-endian base64 in JSON, got {}",
        value["pending_interface_temperatures_c"]
    );

    let from_value: GroundDomainState =
        serde_json::from_value(value).expect("Value round-trip decodes");
    let json = serde_json::to_string(&state).expect("finite GroundDomainState encodes to JSON");
    let from_str: GroundDomainState =
        serde_json::from_str(&json).expect("JSON string round-trip decodes");
    for round_tripped in [&from_value, &from_str] {
        assert_eq!(
            round_tripped
                .cell_temperatures_c
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            state
                .cell_temperatures_c
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            "cell_temperatures_c must round-trip bitwise (including -0.0)"
        );
        assert_eq!(
            round_tripped
                .pending_interface_temperatures_c
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            state
                .pending_interface_temperatures_c
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            "pending_interface_temperatures_c must round-trip bitwise (including -0.0)"
        );
    }

    // Empty vectors encode as empty strings and round-trip cleanly.
    let empty = GroundDomainState {
        cell_temperatures_c: Vec::new(),
        pending_interface_temperatures_c: Vec::new(),
    };
    let empty_value = serde_json::to_value(&empty).expect("empty state encodes");
    assert_eq!(empty_value["cell_temperatures_c"].as_str(), Some(""));
    assert_eq!(
        empty_value["pending_interface_temperatures_c"].as_str(),
        Some("")
    );
    let empty_round_trip: GroundDomainState =
        serde_json::from_value(empty_value).expect("empty state decodes");
    assert_eq!(empty_round_trip, empty);

    // Non-finite values must fail closed during JSON serialization.
    for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let bad_cells = GroundDomainState {
            cell_temperatures_c: vec![10.0, non_finite],
            pending_interface_temperatures_c: vec![12.0],
        };
        assert!(
            serde_json::to_string(&bad_cells).is_err(),
            "encoding non-finite cell temperature {non_finite} must fail closed"
        );
        let bad_pending = GroundDomainState {
            cell_temperatures_c: vec![10.0],
            pending_interface_temperatures_c: vec![non_finite],
        };
        assert!(
            serde_json::to_string(&bad_pending).is_err(),
            "encoding non-finite pending temperature {non_finite} must fail closed"
        );
    }

    // Strict JSON decode must fail closed on malformed base64, bad padding,
    // non-multiple-of-8 byte lengths, non-finite IEEE-754 bit patterns, and
    // legacy JSON number arrays.
    for (label, payload) in [
        (
            "legacy numeric array",
            r#"{"cell_temperatures_c":[10.0],"pending_interface_temperatures_c":""}"#,
        ),
        (
            "invalid base64 alphabet",
            r#"{"cell_temperatures_c":"!!!!","pending_interface_temperatures_c":""}"#,
        ),
        (
            "missing base64 padding",
            r#"{"cell_temperatures_c":"AAAAAAAAJEA","pending_interface_temperatures_c":""}"#,
        ),
        (
            "non-canonical base64 padding",
            r#"{"cell_temperatures_c":"AAAAAAAAJEA==","pending_interface_temperatures_c":""}"#,
        ),
        (
            "non-canonical base64 trailing bits",
            r#"{"cell_temperatures_c":"AAAAAAAAJEB=","pending_interface_temperatures_c":""}"#,
        ),
        (
            "trailing garbage after base64 padding",
            r#"{"cell_temperatures_c":"AAAAAAAAJEA=AAAA","pending_interface_temperatures_c":""}"#,
        ),
        (
            "byte length not multiple of 8",
            r#"{"cell_temperatures_c":"AAAAAA==","pending_interface_temperatures_c":""}"#,
        ),
        (
            "encoded NaN bits",
            r#"{"cell_temperatures_c":"AAAAAAAA+H8=","pending_interface_temperatures_c":""}"#,
        ),
        (
            "encoded +Infinity bits",
            r#"{"cell_temperatures_c":"","pending_interface_temperatures_c":"AAAAAAAA8H8="}"#,
        ),
        (
            "encoded -Infinity bits",
            r#"{"cell_temperatures_c":"","pending_interface_temperatures_c":"AAAAAAAA8P8="}"#,
        ),
    ] {
        assert!(
            serde_json::from_str::<GroundDomainState>(payload).is_err(),
            "{label}: malformed compact JSON payload must fail closed"
        );
    }
}

#[test]
fn ground_domain_state_json_base64_matches_standard_engine_for_all_lengths() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    for len in 0..=40 {
        let cell_temperatures_c: Vec<f64> = (0..len)
            .map(|index| index as f64 * 0.25 - 5.0 + len as f64)
            .collect();
        let pending_interface_temperatures_c: Vec<f64> = (0..len)
            .map(|index| -(index as f64) * 0.125 + 0.5)
            .collect();
        let state = GroundDomainState {
            cell_temperatures_c: cell_temperatures_c.clone(),
            pending_interface_temperatures_c: pending_interface_temperatures_c.clone(),
        };
        let expected_cells = STANDARD.encode(
            cell_temperatures_c
                .iter()
                .flat_map(|value| value.to_bits().to_le_bytes())
                .collect::<Vec<_>>(),
        );
        let expected_pending = STANDARD.encode(
            pending_interface_temperatures_c
                .iter()
                .flat_map(|value| value.to_bits().to_le_bytes())
                .collect::<Vec<_>>(),
        );

        let value = serde_json::to_value(&state).expect("finite state encodes to Value");
        assert_eq!(
            value["cell_temperatures_c"].as_str(),
            Some(expected_cells.as_str()),
            "len {len}: cell_temperatures_c must match padded standard base64"
        );
        assert_eq!(
            value["pending_interface_temperatures_c"].as_str(),
            Some(expected_pending.as_str()),
            "len {len}: pending_interface_temperatures_c must match padded standard base64"
        );

        let json = serde_json::to_string(&state).expect("finite state encodes to JSON");
        let from_str: GroundDomainState =
            serde_json::from_str(&json).expect("JSON string round-trip decodes");
        let from_value: GroundDomainState =
            serde_json::from_value(value).expect("Value round-trip decodes");
        for round_tripped in [from_str, from_value] {
            assert_eq!(
                round_tripped
                    .cell_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                state
                    .cell_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                "len {len}: cell_temperatures_c must round-trip bitwise"
            );
            assert_eq!(
                round_tripped
                    .pending_interface_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                state
                    .pending_interface_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                "len {len}: pending_interface_temperatures_c must round-trip bitwise"
            );
        }
    }
}

#[derive(Default)]
struct FailOnPaddedBase64 {
    failed: bool,
}

impl serde_json::ser::Formatter for FailOnPaddedBase64 {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        if !self.failed && fragment.ends_with('=') {
            self.failed = true;
            return Err(std::io::Error::other("injected string write failure"));
        }
        serde_json::ser::CompactFormatter.write_string_fragment(writer, fragment)
    }
}

#[test]
fn ground_domain_state_json_falls_back_for_oversized_payloads_and_recovers_after_writer_error() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    let values: Vec<f64> = (0..1024).map(|index| index as f64 * 0.5 - 20.0).collect();
    let state = GroundDomainState {
        cell_temperatures_c: values.clone(),
        pending_interface_temperatures_c: vec![12.0, 13.0],
    };
    let packed: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_bits().to_le_bytes())
        .collect();
    let expected_cells = STANDARD.encode(&packed);
    assert!(
        expected_cells.len() > 8 * 1024,
        "precondition: encoded payload ({} chars) exceeds the reusable buffer cap",
        expected_cells.len()
    );
    let json = serde_json::to_string(&state).expect("oversized payload encodes");
    assert!(
        json.contains(&expected_cells),
        "oversized payload must use the same padded standard base64 wire"
    );
    let decoded: GroundDomainState =
        serde_json::from_str(&json).expect("oversized payload round-trips");
    assert_eq!(decoded, state);

    let small = GroundDomainState {
        cell_temperatures_c: vec![1.0, 2.0, 3.0],
        pending_interface_temperatures_c: vec![4.0],
    };
    let mut failed_output = Vec::new();
    let mut failing_serializer =
        serde_json::Serializer::with_formatter(&mut failed_output, FailOnPaddedBase64::default());
    serde::Serialize::serialize(&small, &mut failing_serializer)
        .expect_err("the injected writer failure must propagate");
    let small_packed: Vec<u8> = small
        .cell_temperatures_c
        .iter()
        .flat_map(|value| value.to_bits().to_le_bytes())
        .collect();
    let small_json = serde_json::to_string(&small).expect("valid state serializes after the error");
    assert!(
        small_json.contains(&STANDARD.encode(&small_packed)),
        "a failed string write must not contaminate the next serialization"
    );
    let decoded_small: GroundDomainState =
        serde_json::from_str(&small_json).expect("valid state round-trips after the error");
    assert_eq!(decoded_small, small);
}

struct ReenterOnPaddedBase64 {
    state: GroundDomainState,
    nested_json: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    reentered: bool,
}

impl serde_json::ser::Formatter for ReenterOnPaddedBase64 {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        if !self.reentered && fragment.ends_with('=') {
            self.reentered = true;
            let json = serde_json::to_string(&self.state).map_err(std::io::Error::other)?;
            self.nested_json.borrow_mut().replace(json);
        }
        serde_json::ser::CompactFormatter.write_string_fragment(writer, fragment)
    }
}

#[test]
fn ground_domain_state_json_reentrant_serialization_uses_independent_buffers() {
    let state = GroundDomainState {
        cell_temperatures_c: vec![1.0, 2.0],
        pending_interface_temperatures_c: vec![4.0],
    };
    let expected = serde_json::to_string(&state).expect("baseline JSON serialization");
    let nested_json = std::rc::Rc::new(std::cell::RefCell::new(None));
    let formatter = ReenterOnPaddedBase64 {
        state: state.clone(),
        nested_json: std::rc::Rc::clone(&nested_json),
        reentered: false,
    };
    let mut output = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut output, formatter);
    serde::Serialize::serialize(&state, &mut serializer)
        .expect("reentrant JSON serialization succeeds");

    assert_eq!(output, expected.as_bytes());
    assert_eq!(
        nested_json.borrow().as_deref(),
        Some(expected.as_str()),
        "nested serialization must not borrow or clear the outer encoding buffer"
    );
}

#[test]
fn vertical_edge_and_refined_domains_stay_within_domain_memory_budget() {
    let mut vertical_edge = basement_config(125.42, 45.72, 2.1336);
    vertical_edge.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
        extent_m: 1.2,
        r_m2_k_w: 1.5,
    });
    let mut refined = slab_config(140.0, 50.0);
    refined.mesh = MeshConfig {
        minimum_cell_size_m: 0.15,
        x_growth_ratio: 1.6,
        z_growth_ratio: 1.3,
    };
    for (label, config) in [("vertical edge", vertical_edge), ("refined", refined)] {
        let domain = GroundDomain2D::new(&config)
            .unwrap_or_else(|err| panic!("{label} domain must construct within 8 KiB: {err}"));
        assert!(
            domain.memory_footprint_bytes() <= 8 * 1024,
            "{label} domain footprint {} exceeds 8 KiB",
            domain.memory_footprint_bytes()
        );
    }
}
