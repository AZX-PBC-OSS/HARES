//! Cross-foundation integration tests for the envelope-mutation foundations,
//! composed across crate boundaries the way the live pipeline will drive them
//! once the retrofit is wired into the dwelling:
//!
//! - the pure-SI `EnvelopePatch` composition algebra (`hares-types`) feeding
//!   the post-LUT retrofit helpers (`hares-core::envelope_retrofit`) on a
//!   multi-boundary building;
//! - real before/after `hares_envelope::assemble_building_rc` assembly of
//!   unretrofitted and retrofitted boundary RC stacks, with the targeted
//!   window's post-LUT thermal input, assembled conductance, and the
//!   untouched skylight checked against the analytic expectations;
//! - the conservative thermal state remap (`hares-envelope::thermal_remap`)
//!   across the topology change the retrofit induces;
//! - the selective thermal-epoch guards on `ObservationPlan`
//!   (`hares-core::observation`) and `FleetObservationPlan` /
//!   `BatchObservationPlan` (`hares-fleet`) over real assembled dwellings.
//!
//! Every fixture drives the real cross-crate types and the real RC assembler;
//! no internal doubles, no wall-clock dependence.

use std::path::PathBuf;

use chrono::{DateTime, Duration};
use hares_core::envelope_retrofit::apply_post_lut_envelope_patch;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_envelope::thermal_remap::{
    BoundaryNodeChain, ChainNode, ChainRemapMode, ThermalRemapError, ThermalStateProvenance,
    ZoneAirSlot, remap_boundary_chain, remap_thermal_state,
};
use hares_envelope::{
    BoundaryDiagnostic, BoundaryInput, BuildingRC, EnvelopeDiagnostics, ExteriorTarget,
    GroundDriver, InteriorLwrMethod, LayerInput, PrecomputedRCLayer, ZoneInput,
    assemble_building_rc, derive_zone_capacitances,
};
use hares_fleet::{FleetError, SteppableFleet};
use hares_input::hpxml::building::XmlNode;
use hares_input::hpxml::{
    Boundary, BoundaryType, Building, Site, SlabThermalSpec, Window, WindowHeight, Zone, ZoneType,
};
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_physics::constants::{CONCRETE_CP_J_KG_K, CONCRETE_DENSITY_KG_M3};
use hares_physics::film_coefficients::{
    AirFilmBoundaryType, StandardAirFilmBoundary, standard_combined_air_film_r,
};
use hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
use hares_physics::solar::{OverhangGeometry, window_u_factor_decomposition};
use hares_types::{
    Conditioning, EnvelopePatch, HaresError, SpaceKind, WindowOverhangPatch, ZoneKey, ZoneRef,
};

// -- Shared fixture constants -------------------------------------------------

/// Driving temperatures the fixture state vectors and chain anchors use, so
/// the remap's preservation and reconstruction assertions have realistic,
/// distinct values to compare.
const OUTDOOR_TEMP_C: f64 = -5.0;
const GROUND_TEMP_C: f64 = 10.0;
/// Zone air temperatures by zone index: conditioned, attic, garage.
const ZONE_AIR_TEMPS_C: [f64; 3] = [20.0, 8.0, 12.0];
/// Old solved interior-surface temperatures by zone index. These are
/// deliberately distinct from zone air: a missing surface anchor must produce
/// a zero slope, never an air-temperature substitute.
const INTERIOR_SURFACE_TEMPS_C: [f64; 3] = [19.25, 7.5, 11.5];

/// The site-specific outdoor film resistance the fixture windows carry. A
/// deliberately distinctive value so a preserved film is provable on bits.
const SITE_OUTDOOR_FILM_R_M2_K_W: f64 = 0.041;
const INTERIOR_FILM_R_M2_K_W: f64 = 0.12;

/// The fixture building's three zones: conditioned, attic, garage.
const N_ZONES: usize = 3;

// -- Building and boundary-input fixtures -------------------------------------

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn test_zone(zone_type: ZoneType) -> Zone {
    let (key, kind, conditioning) = match zone_type {
        ZoneType::Conditioned => ("conditioned", SpaceKind::Indoor, Conditioning::Conditioned),
        ZoneType::Attic => ("attic", SpaceKind::Attic, Conditioning::Unconditioned),
        ZoneType::Garage => ("garage", SpaceKind::Garage, Conditioning::Unconditioned),
        other => panic!("{other:?} is not part of the foundation fixture"),
    };
    Zone {
        key: ZoneKey::from(key),
        kind,
        conditioning,
        display_name: None,
        residual_partition_mass_area_m2: None,
        floor_area_m2: Some(100.0),
        volume_m3: Some(250.0),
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

fn legacy_zone_ref(zone_type: &ZoneType) -> ZoneRef {
    match zone_type {
        ZoneType::Conditioned => ZoneRef::modelled("conditioned"),
        ZoneType::Attic => ZoneRef::modelled("attic"),
        ZoneType::Garage => ZoneRef::modelled("garage"),
        ZoneType::Outdoor => ZoneRef::Outdoor,
        ZoneType::Ground => ZoneRef::Ground,
        ZoneType::Adjacent => ZoneRef::Adiabatic,
        ZoneType::Other(raw) => ZoneRef::Other(raw.clone()),
        other => panic!("{other:?} is not part of the foundation fixture"),
    }
}

fn test_building(boundaries: Vec<Boundary>, windows: Vec<Window>) -> Building {
    Building {
        site: Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: None,
            longitude_deg: None,
            utc_offset_h: None,
            dst_observed: None,
            dst_window: None,
        },
        zones: vec![
            test_zone(ZoneType::Conditioned),
            test_zone(ZoneType::Attic),
            test_zone(ZoneType::Garage),
        ],
        boundaries,
        windows,
        skylights: Vec::new(),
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
        residential_facility_type: None,
        temperature_capacitance_multiplier: 7.0,
        defrost_model_type: None,
        hvac_deadband_c: None,
        climate_zone_iecc: None,
        soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        soil_volumetric_heat_capacity_j_m3_k: None,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
        details_xml: XmlNode {
            name: "root".into(),
            attrs: Default::default(),
            text: String::new(),
            children: Vec::new(),
        },
        unavailable_periods: Vec::new(),
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
    }
}

fn boundary(
    id: &str,
    boundary_type: BoundaryType,
    interior: ZoneType,
    exterior: ZoneType,
    area_m2: f64,
    tilt_deg: f64,
) -> Boundary {
    Boundary {
        id: id.to_string(),
        boundary_type,
        area_m2,
        azimuth_deg: None,
        assembly_r_value_m2_k_w: None,
        r_value_layers_m2_k_w: Vec::new(),
        interior: legacy_zone_ref(&interior),
        exterior: legacy_zone_ref(&exterior),
        material_layers: Vec::new(),
        construction_type: None,
        finish_type: None,
        insulation_details: None,
        has_radiant_barrier: false,
        solar_absorptance: None,
        emittance: None,
        tilt_deg: Some(tilt_deg),
        framing_factor: None,
        lut_boundary_name: None,
        partition_finish: None,
        conductive_door_link: None,
        floor_or_ceiling: None,
        perimeter_m: None,
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: None,
        slab_spec: None,
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
        exterior_override: None,
    }
}

fn window_record(id: &str) -> Window {
    Window {
        id: id.to_string(),
        area_m2: 4.0,
        azimuth_deg: Some(180.0),
        u_factor_w_m2_k: Some(1.5),
        shgc: Some(0.4),
        interior_shading_fraction: 1.0,
        winter_shading_fraction: 1.0,
        fraction_operable: 0.0,
        exterior_shading_summer: 1.0,
        exterior_shading_winter: 1.0,
        attached_to_wall_id: None,
        height: None,
        overhang: None,
    }
}

/// The slab thermal spec the fixture slab carries: a partial under-slab edge
/// placement plus a vertical perimeter strip, both of which the retrofit must
/// preserve.
fn slab_spec() -> SlabThermalSpec {
    SlabThermalSpec {
        connected_space: None,
        burial_depth_m: 0.0,
        exposed_perimeter_m: 40.0,
        thickness_m: 0.1016,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        perimeter_insulation_r_m2_k_w: 2.0,
        perimeter_insulation_depth_m: 0.6,
        under_slab_insulation_r_m2_k_w: 1.5,
        under_slab_insulation_width_m: 1.2,
        under_slab_insulation_spans_entire_slab: false,
        exterior_horizontal_insulation_r_m2_k_w: 0.0,
        exterior_horizontal_insulation_width_m: 0.0,
        wall_thickness_m: hares_physics::ground::ISO13370_DEFAULT_WALL_THICKNESS_M,
    }
}

/// The multi-boundary fixture building: conditioned attic ceiling, exterior
/// wall, conditioned slab, unconditioned garage roof deck, vertical exterior
/// window, skylight, and steel door.
fn foundation_building() -> Building {
    let mut building = test_building(
        vec![
            boundary(
                "attic-floor",
                BoundaryType::Floor,
                ZoneType::Conditioned,
                ZoneType::Attic,
                10.0,
                0.0,
            ),
            boundary(
                "exterior-wall",
                BoundaryType::Wall,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
                10.0,
                90.0,
            ),
            boundary(
                "slab",
                BoundaryType::Slab,
                ZoneType::Conditioned,
                ZoneType::Ground,
                100.0,
                180.0,
            ),
            boundary(
                "garage-roof",
                BoundaryType::Roof,
                ZoneType::Garage,
                ZoneType::Outdoor,
                10.0,
                0.0,
            ),
            boundary(
                "win",
                BoundaryType::Window,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
                4.0,
                90.0,
            ),
            boundary(
                "sky",
                BoundaryType::Skylight,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
                4.0,
                45.0,
            ),
            boundary(
                "steel-door",
                BoundaryType::Door,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
                2.0,
                90.0,
            ),
            boundary(
                "garage-floor",
                BoundaryType::Floor,
                ZoneType::Conditioned,
                ZoneType::Garage,
                10.0,
                180.0,
            ),
        ],
        vec![window_record("win")],
    );
    building.skylights = vec![window_record("sky")];
    building.boundaries[2].slab_spec = Some(slab_spec());
    building
}

fn boundary_input(
    area_m2: f64,
    interior_zone_idx: usize,
    exterior: ExteriorTarget,
) -> BoundaryInput {
    BoundaryInput {
        area_m2,
        interior_zone_idx,
        exterior,
        material_layers: Vec::new(),
        precomputed_rc: Vec::new(),
        exterior_extra_r_m2_k_w: 0.0,
        fallback_r_m2_k_w: 2.5,
        r_film_interior_m2_k_w: INTERIOR_FILM_R_M2_K_W,
        r_film_exterior_m2_k_w: SITE_OUTDOOR_FILM_R_M2_K_W,
        framing_factor: None,
        interior_emissivity: 0.9,
        exterior_emissivity: 0.9,
        ground_driver: GroundDriver::legacy_kusuda(0.5),
        reported_r_total_m2_k_w: None,
        #[cfg(feature = "observe")]
        used_default_r: false,
    }
}

fn material_layer(
    thickness_m: f64,
    conductivity_w_m_k: f64,
    density_kg_m3: f64,
    specific_heat_j_kg_k: f64,
) -> LayerInput {
    LayerInput {
        thickness_m,
        conductivity_w_m_k,
        density_kg_m3,
        specific_heat_j_kg_k,
        area_m2: 10.0,
    }
}

fn precomputed_layer(resistance_m2_k_w: f64, capacitance_kj_m2_k: f64) -> PrecomputedRCLayer {
    PrecomputedRCLayer {
        resistance_m2_k_w,
        capacitance_kj_m2_k,
    }
}

/// The unretrofitted boundary inputs for [`foundation_building`], aligned by
/// boundary index. The wall carries real material layers whose ISO diurnal
/// sub-layer count changes under `wall_r_mult`, the slab and door carry LUT
/// style precomputed stacks, and the fenestration takes the fallback-R path.
fn foundation_inputs() -> Vec<BoundaryInput> {
    // The fixture slab's concrete layer, mirroring the Kiva slab layer stack's
    // concrete build-up (public constants, same build-up the retrofit emits).
    let concrete_r_m2_k_w = 0.1016 / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
    let concrete_cap_kj_m2_k = CONCRETE_DENSITY_KG_M3 * CONCRETE_CP_J_KG_K * 0.1016 / 1000.0;

    let mut inputs = vec![
        boundary_input(10.0, 0, ExteriorTarget::Zone(1)),
        boundary_input(10.0, 0, ExteriorTarget::Outdoor),
        boundary_input(100.0, 0, ExteriorTarget::Ground),
        boundary_input(10.0, 2, ExteriorTarget::Outdoor),
        boundary_input(4.0, 0, ExteriorTarget::Outdoor),
        boundary_input(4.0, 0, ExteriorTarget::Outdoor),
        boundary_input(2.0, 0, ExteriorTarget::Outdoor),
        boundary_input(10.0, 0, ExteriorTarget::Zone(2)),
    ];
    inputs[0].precomputed_rc = vec![precomputed_layer(0.5, 20.0)];
    inputs[1].material_layers = vec![
        material_layer(0.02, 0.16, 900.0, 1000.0),
        material_layer(0.14, 0.045, 20.0, 1000.0),
    ];
    inputs[2].precomputed_rc = vec![precomputed_layer(concrete_r_m2_k_w, concrete_cap_kj_m2_k)];
    inputs[3].precomputed_rc = vec![precomputed_layer(0.3, 12.0)];
    inputs[4].fallback_r_m2_k_w = 0.3;
    inputs[5].fallback_r_m2_k_w = 0.5;
    inputs[6].precomputed_rc = vec![precomputed_layer(0.2, 8.0)];
    inputs[7].material_layers = vec![
        material_layer(0.02, 0.16, 900.0, 1000.0),
        material_layer(0.10, 0.045, 20.0, 1000.0),
    ];
    inputs
}

/// The composed retrofit the foundation flow applies: two sequentially
/// composed patches whose overlay adds attic and floor R, triples the wall R,
/// retargets the window thermally and optically, upgrades the steel door, and
/// switches the infiltration representation to ACH50.
fn first_patch() -> EnvelopePatch {
    EnvelopePatch {
        attic_r_add_m2_k_w: Some(0.5),
        wall_r_mult: Some(1.5),
        floor_r_add_m2_k_w: Some(0.5),
        window_shgc: Some(0.35),
        window_overhang: Some(WindowOverhangPatch {
            depth_m: 0.5,
            top_offset_m: 0.1,
            height_m: Some(1.5),
        }),
        ..EnvelopePatch::default()
    }
}

fn second_patch() -> EnvelopePatch {
    EnvelopePatch {
        attic_r_add_m2_k_w: Some(0.75),
        wall_r_mult: Some(2.0),
        floor_r_add_m2_k_w: Some(1.0),
        window_u_w_m2_k: Some(1.8),
        door_u_w_m2_k: Some(4.0),
        window_exterior_shading_summer: Some(0.5),
        window_overhang: Some(WindowOverhangPatch {
            depth_m: 0.75,
            top_offset_m: 0.125,
            height_m: None,
        }),
        ach50_new: Some(2.0),
        ..EnvelopePatch::default()
    }
}

fn composed_patch() -> EnvelopePatch {
    first_patch()
        .compose(&second_patch())
        .expect("the two foundation patches compose")
}

/// Apply `patches` in order to a fresh foundation fixture, returning the
/// mutated building for sequential-versus-composed comparison.
fn apply_foundation_patches(patches: &[EnvelopePatch]) -> Building {
    let mut building = foundation_building();
    let mut inputs = foundation_inputs();
    for patch in patches {
        apply_post_lut_envelope_patch(patch, &mut building, &mut inputs)
            .expect("the foundation patch applies");
    }
    building
}

/// Set every competing infiltration representation so the ACH50 target's
/// clearing behaviour is exercised against all of them at once.
fn seed_competing_infiltration_fields(building: &mut Building) {
    building.infiltration_ach50 = Some(5.0);
    building.infiltration_cfm50 = Some(1500.0);
    building.infiltration_ela_cm2 = Some(800.0);
    building.infiltration_constant_ach = Some(0.5);
    building.infiltration_ach_natural = Some(0.3);
    building.infiltration_cfm_natural = Some(90.0);
}

// -- Bitwise comparison helpers -----------------------------------------------

fn assert_close(actual: f64, expected: f64, label: &str) {
    let tolerance = 64.0 * f64::EPSILON * actual.abs().max(expected.abs()).max(1.0);
    assert!(
        (actual - expected).abs() <= tolerance,
        "{label}: expected {expected}, got {actual} (tolerance {tolerance})"
    );
}

fn assert_input_bitwise_eq(actual: &BoundaryInput, expected: &BoundaryInput) {
    assert_eq!(actual.area_m2.to_bits(), expected.area_m2.to_bits());
    assert_eq!(actual.interior_zone_idx, expected.interior_zone_idx);
    assert_eq!(actual.exterior, expected.exterior);
    assert_eq!(
        actual.fallback_r_m2_k_w.to_bits(),
        expected.fallback_r_m2_k_w.to_bits()
    );
    assert_eq!(
        actual.r_film_interior_m2_k_w.to_bits(),
        expected.r_film_interior_m2_k_w.to_bits()
    );
    assert_eq!(
        actual.r_film_exterior_m2_k_w.to_bits(),
        expected.r_film_exterior_m2_k_w.to_bits()
    );
    assert_eq!(
        actual.exterior_extra_r_m2_k_w.to_bits(),
        expected.exterior_extra_r_m2_k_w.to_bits()
    );
    assert_eq!(
        actual.framing_factor.map(f64::to_bits),
        expected.framing_factor.map(f64::to_bits)
    );
    assert_eq!(actual.precomputed_rc.len(), expected.precomputed_rc.len());
    for (actual, expected) in actual.precomputed_rc.iter().zip(&expected.precomputed_rc) {
        assert_eq!(
            actual.resistance_m2_k_w.to_bits(),
            expected.resistance_m2_k_w.to_bits()
        );
        assert_eq!(
            actual.capacitance_kj_m2_k.to_bits(),
            expected.capacitance_kj_m2_k.to_bits()
        );
    }
    assert_eq!(actual.material_layers.len(), expected.material_layers.len());
    for (actual, expected) in actual.material_layers.iter().zip(&expected.material_layers) {
        assert_eq!(actual.thickness_m.to_bits(), expected.thickness_m.to_bits());
        assert_eq!(
            actual.conductivity_w_m_k.to_bits(),
            expected.conductivity_w_m_k.to_bits()
        );
        assert_eq!(
            actual.density_kg_m3.to_bits(),
            expected.density_kg_m3.to_bits()
        );
        assert_eq!(
            actual.specific_heat_j_kg_k.to_bits(),
            expected.specific_heat_j_kg_k.to_bits()
        );
        assert_eq!(actual.area_m2.to_bits(), expected.area_m2.to_bits());
    }
    assert_eq!(
        actual.interior_emissivity.to_bits(),
        expected.interior_emissivity.to_bits()
    );
    assert_eq!(
        actual.exterior_emissivity.to_bits(),
        expected.exterior_emissivity.to_bits()
    );
    assert_eq!(actual.ground_driver, expected.ground_driver);
    assert_eq!(
        actual.reported_r_total_m2_k_w.map(f64::to_bits),
        expected.reported_r_total_m2_k_w.map(f64::to_bits)
    );
    #[cfg(feature = "observe")]
    assert_eq!(actual.used_default_r, expected.used_default_r);
}

/// The thermally observable part of one boundary's assembled RC diagnostics:
/// every field the retrofit may move, compared on bits. Node identities are
/// excluded because a re-discretized neighbour legitimately renumbers them.
fn assert_boundary_diagnostic_thermally_unchanged(
    actual: &BoundaryDiagnostic,
    expected: &BoundaryDiagnostic,
) {
    assert_eq!(actual.ua_w_per_k.to_bits(), expected.ua_w_per_k.to_bits());
    assert_eq!(
        actual.r_total_m2_k_w.to_bits(),
        expected.r_total_m2_k_w.to_bits()
    );
    assert_eq!(
        actual.capacitance_j_k.to_bits(),
        expected.capacitance_j_k.to_bits()
    );
    assert_eq!(actual.n_rc_nodes, expected.n_rc_nodes);
    assert_eq!(actual.path, expected.path);
    assert_eq!(
        actual.r_zone_to_inner_m2_k_w.map(f64::to_bits),
        expected.r_zone_to_inner_m2_k_w.map(f64::to_bits)
    );
    assert_eq!(
        actual.r_outer_half_m2_k_w.map(f64::to_bits),
        expected.r_outer_half_m2_k_w.map(f64::to_bits)
    );
    assert_eq!(
        actual.r_inner_half_m2_k_w.map(f64::to_bits),
        expected.r_inner_half_m2_k_w.map(f64::to_bits)
    );
}

// -- RC assembly and provenance derivation ------------------------------------

fn zone_capacitances() -> Vec<f64> {
    derive_zone_capacitances(
        &[
            ZoneInput {
                floor_area_m2: Some(48.0),
                volume_m3: Some(120.0),
                temperature_capacitance_multiplier: 7.0,
            },
            ZoneInput {
                floor_area_m2: Some(24.0),
                volume_m3: Some(60.0),
                temperature_capacitance_multiplier: 7.0,
            },
            ZoneInput {
                floor_area_m2: Some(24.0),
                volume_m3: Some(60.0),
                temperature_capacitance_multiplier: 7.0,
            },
        ],
        hares_physics::air_properties::standard_pressure_pa(0.0),
    )
    .expect("the fixture zone capacitances derive")
}

/// Assemble a fixture boundary-input slice into the real RC network.
///
/// `ScriptF` keeps every allocated layer node a capacitor node, so the
/// provenance derivation below can read the assembler's contiguous per-
/// boundary node allocation from the public tables; `StarMesh` interleaves
/// floating surface nodes the diagnostics do not expose.
fn assemble(inputs: &[BoundaryInput]) -> (BuildingRC, EnvelopeDiagnostics) {
    assemble_building_rc(
        inputs,
        N_ZONES,
        &zone_capacitances(),
        InteriorLwrMethod::ScriptF,
    )
    .expect("the fixture building assembles")
}

/// Derive the thermal-state provenance an assembled `BuildingRC` implies.
///
/// This is the derivation the assembler will emit directly once provenance
/// emission lands on `BuildingRC`: zone air rows from the zone table, and
/// one chain per boundary holding the boundary's contiguous run of capacitor
/// nodes in spatial (exterior to interior) order. The derivation cross-checks
/// both end nodes of every chain against the assembler's own `layer_info`, so
/// an assembly change that breaks the contiguous-allocation contract fails
/// loudly here instead of silently mis-describing the chains.
fn thermal_provenance(
    rc: &BuildingRC,
    diagnostics: &EnvelopeDiagnostics,
) -> ThermalStateProvenance {
    let zone_air = rc
        .zone_state_rows
        .iter()
        .enumerate()
        .map(|(zone_idx, &state_index)| ZoneAirSlot {
            zone_id: hares_types::ZoneId((zone_idx + 1) as u16),
            state_index,
        })
        .collect();

    let mut chains = Vec::new();
    let mut next_node_id = 1_000_u32;
    for diagnostic in &diagnostics.boundaries {
        if diagnostic.n_rc_nodes == 0 {
            continue;
        }
        let nodes = (0..diagnostic.n_rc_nodes)
            .map(|offset| {
                let node_id = hares_envelope::NodeId(next_node_id + offset as u32);
                ChainNode {
                    node_id,
                    state_index: rc.node_index[&node_id],
                    capacitance_j_k: rc.node_capacitances[&node_id],
                }
            })
            .collect::<Vec<_>>();
        let info = &rc.layer_info[&diagnostic.boundary_idx];
        assert_eq!(
            nodes.first().expect("non-empty chain").node_id,
            info.outer_node,
            "boundary {}: the derived chain's exterior end must match the assembler's outer node",
            diagnostic.boundary_idx
        );
        assert_eq!(
            nodes.last().expect("non-empty chain").node_id,
            info.inner_node,
            "boundary {}: the derived chain's interior end must match the assembler's inner node",
            diagnostic.boundary_idx
        );
        let (start_anchor_temp_c, end_anchor_temp_c) = chain_anchors(diagnostic);
        chains.push(BoundaryNodeChain {
            boundary_idx: diagnostic.boundary_idx,
            layer_idx: 0,
            nodes,
            start_anchor_temp_c,
            end_anchor_temp_c,
        });
        next_node_id += diagnostic.n_rc_nodes as u32;
    }

    ThermalStateProvenance {
        state_len: rc.internal_node_order.len(),
        zone_air,
        chains,
    }
}

/// Old solved surface temperatures at a chain's exposed faces: the exterior
/// driving temperature on the start face and the interior surface temperature
/// on the end face. An inter-zone exterior anchor is unavailable and stays
/// missing rather than borrowing either zone's air temperature.
fn chain_anchors(diagnostic: &BoundaryDiagnostic) -> (Option<f64>, Option<f64>) {
    let interior_temp = INTERIOR_SURFACE_TEMPS_C[diagnostic.interior_zone_idx];
    let start = match diagnostic.exterior_target {
        ExteriorTarget::Outdoor => Some(OUTDOOR_TEMP_C),
        ExteriorTarget::Ground => Some(GROUND_TEMP_C),
        ExteriorTarget::Zone(_) => None,
    };
    (start, Some(interior_temp))
}

/// A physically plausible old solved state for the fixture building: zone air
/// at the driving zone temperatures and each chain interpolated between its
/// anchors with distinct per-node offsets, so preservation and remap
/// assertions compare meaningful non-uniform profiles.
fn fixture_old_state(provenance: &ThermalStateProvenance) -> Vec<f64> {
    let mut state = vec![0.0; provenance.state_len];
    for (zone_idx, slot) in provenance.zone_air.iter().enumerate() {
        state[slot.state_index] = ZONE_AIR_TEMPS_C[zone_idx];
    }
    for chain in &provenance.chains {
        let n = chain.nodes.len();
        for (position, node) in chain.nodes.iter().enumerate() {
            let fraction = (position + 1) as f64 / (n + 1) as f64;
            let start = chain.start_anchor_temp_c.unwrap_or(GROUND_TEMP_C);
            let end = chain.end_anchor_temp_c.unwrap_or(GROUND_TEMP_C);
            state[node.state_index] = start + fraction * (end - start);
        }
    }
    state
}

// -- The integration tests ----------------------------------------------------

/// Two sequentially composed `EnvelopePatch`es form one canonical overlay
/// that survives a `postcard` round-trip and drives the post-LUT retrofit on
/// the multi-boundary building: every field lands on exactly its targeted
/// boundary, the conditioned slab's partial under-slab edge insulation is
/// preserved, the skylight is untouched, and the composed single application
/// agrees with applying the two patches one after another.
#[test]
fn composed_patches_round_trip_and_drive_the_post_lut_retrofit() {
    let composed = composed_patch();

    // The composition algebra's cross-crate outcome: additive R accumulation,
    // multiplicative wall accumulation, last-effective-wins absolutes.
    assert_eq!(composed.attic_r_add_m2_k_w, Some(1.25));
    assert_eq!(composed.wall_r_mult, Some(3.0));
    assert_eq!(composed.floor_r_add_m2_k_w, Some(1.5));
    assert_eq!(composed.window_u_w_m2_k, Some(1.8));
    assert_eq!(composed.window_shgc, Some(0.35));
    assert_eq!(composed.door_u_w_m2_k, Some(4.0));
    assert_eq!(composed.ach50_new, Some(2.0));

    // The canonical overlay is the serialized artifact: a postcard round-trip
    // preserves it exactly, so a checkpointed patch rebuilds the same retrofit.
    let encoded = postcard::to_allocvec(&composed).expect("the composed patch encodes");
    let decoded: EnvelopePatch =
        postcard::from_bytes(&encoded).expect("the composed patch decodes");
    assert_eq!(decoded, composed);

    // Apply the composed overlay.
    let mut building = foundation_building();
    seed_competing_infiltration_fields(&mut building);
    let mut inputs = foundation_inputs();
    let unretrofitted_inputs = inputs.clone();
    let unretrofitted_building = building.clone();

    let retrofits = apply_post_lut_envelope_patch(&composed, &mut building, &mut inputs)
        .expect("the composed foundation patch applies");

    // Exactly the conditioned slab is resolved into Kiva retrofit inputs, and
    // its partial under-slab edge insulation survives.
    assert_eq!(retrofits.len(), 1);
    let (slab_index, retrofit) = &retrofits[0];
    assert_eq!(*slab_index, 2);
    assert_eq!(
        retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
        1.5f64.to_bits(),
        "the floor addition becomes the whole-slab insulation"
    );
    assert_eq!(
        retrofit.under_slab_horizontal_insulation,
        Some(hares_physics::ground::SlabEdgeInsulation {
            extent_m: 1.2,
            r_m2_k_w: 1.5,
        }),
        "the partial under-slab edge placement is preserved"
    );
    assert_eq!(retrofit.exterior_horizontal_insulation, None);
    assert_eq!(inputs[2].precomputed_rc.len(), retrofit.layers.len());
    for (input_layer, retrofit_layer) in inputs[2].precomputed_rc.iter().zip(&retrofit.layers) {
        assert_eq!(
            input_layer.resistance_m2_k_w.to_bits(),
            retrofit_layer.resistance_m2_k_w.to_bits()
        );
        assert_eq!(
            input_layer.capacitance_kj_m2_k.to_bits(),
            retrofit_layer.capacitance_kj_m2_k.to_bits()
        );
    }
    assert_eq!(
        building.boundaries[2].slab_spec, unretrofitted_building.boundaries[2].slab_spec,
        "the slab spec itself is never mutated"
    );

    // The attic ceiling's precomputed chain gains exactly one massless
    // exterior layer carrying the accumulated addition.
    assert_eq!(inputs[0].precomputed_rc.len(), 2);
    assert_eq!(
        inputs[0].precomputed_rc[0].resistance_m2_k_w.to_bits(),
        1.25f64.to_bits()
    );
    assert_eq!(
        inputs[0].precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
        0.0f64.to_bits()
    );
    assert_eq!(
        inputs[0].precomputed_rc[1].resistance_m2_k_w.to_bits(),
        unretrofitted_inputs[0].precomputed_rc[0]
            .resistance_m2_k_w
            .to_bits()
    );

    // The exterior wall's material resistance is tripled with every layer's
    // capacitance preserved bit-for-bit.
    let old_wall_r: f64 = inputs_material_resistance(&unretrofitted_inputs[1]);
    let new_wall_r: f64 = inputs_material_resistance(&inputs[1]);
    assert_close(
        new_wall_r,
        3.0 * old_wall_r,
        "the wall material resistance scales",
    );
    for (new_layer, old_layer) in inputs[1]
        .material_layers
        .iter()
        .zip(&unretrofitted_inputs[1].material_layers)
    {
        assert_eq!(
            (new_layer.density_kg_m3 * new_layer.specific_heat_j_kg_k * new_layer.thickness_m)
                .to_bits(),
            (old_layer.density_kg_m3 * old_layer.specific_heat_j_kg_k * old_layer.thickness_m)
                .to_bits(),
            "the wall retrofit preserves each layer's thermal capacitance"
        );
    }

    // The conditioned floor over the garage takes the material-path exterior
    // R addition while keeping its physical layers and framing untouched.
    assert_eq!(
        inputs[7].exterior_extra_r_m2_k_w.to_bits(),
        1.5f64.to_bits(),
        "the floor addition accumulates on the material-path exterior scalar"
    );
    assert_eq!(inputs[7].material_layers.len(), 2);
    assert!(inputs[7].precomputed_rc.is_empty());

    // The garage roof deck receives nothing.
    assert_input_bitwise_eq(&inputs[3], &unretrofitted_inputs[3]);

    // The vertical window's post-LUT thermal input carries the U-factor
    // decomposition with the site's outdoor film preserved, and its record
    // carries the thermal and optical targets.
    let (r_glass, r_int, _) =
        window_u_factor_decomposition(1.8).expect("the target U-factor decomposes");
    assert_eq!(inputs[4].fallback_r_m2_k_w.to_bits(), r_glass.to_bits());
    assert_eq!(inputs[4].r_film_interior_m2_k_w.to_bits(), r_int.to_bits());
    assert_eq!(
        inputs[4].r_film_exterior_m2_k_w.to_bits(),
        SITE_OUTDOOR_FILM_R_M2_K_W.to_bits(),
        "outdoor fenestration keeps the site's combined exterior film"
    );
    let window = &building.windows[0];
    assert_eq!(window.u_factor_w_m2_k, Some(1.8));
    assert_eq!(window.shgc, Some(0.35));
    assert_eq!(window.exterior_shading_summer, 0.5);
    let overhang = window.overhang.expect("the overhang installs");
    let expected_overhang =
        OverhangGeometry::new(0.75, 0.125, 1.5).expect("the overhang geometry builds");
    assert_eq!(
        overhang.depth_m().to_bits(),
        expected_overhang.depth_m().to_bits()
    );
    assert_eq!(
        overhang.top_offset_m().to_bits(),
        expected_overhang.top_offset_m().to_bits()
    );
    assert_eq!(overhang.height_m().to_bits(), 1.5f64.to_bits());
    assert_eq!(window.height, Some(WindowHeight::Configured(1.5)));

    // The skylight's thermal input and record are untouched by every window
    // field.
    assert_input_bitwise_eq(&inputs[5], &unretrofitted_inputs[5]);
    assert_eq!(building.skylights[0], unretrofitted_building.skylights[0]);

    // The steel door's material resistance reaches the U-factor target above
    // the boundary's standard combined rating films, capacitance preserved.
    let door_films = standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type: AirFilmBoundaryType::Door,
        tilt_deg: 90.0,
        floor_or_ceiling: None,
        exterior_adjacent: true,
    });
    let door_target = 1.0 / 4.0 - door_films;
    assert_close(
        inputs[6].precomputed_rc[0].resistance_m2_k_w,
        door_target,
        "the door input reaches the target material resistance",
    );
    assert_eq!(
        inputs[6].precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
        unretrofitted_inputs[6].precomputed_rc[0]
            .capacitance_kj_m2_k
            .to_bits()
    );

    // The ACH50 target owns the infiltration representation: every competing
    // field is cleared.
    assert_eq!(building.infiltration_ach50, Some(2.0));
    assert_eq!(building.infiltration_cfm50, None);
    assert_eq!(building.infiltration_ela_cm2, None);
    assert_eq!(building.infiltration_constant_ach, None);
    assert_eq!(building.infiltration_ach_natural, None);
    assert_eq!(building.infiltration_cfm_natural, None);

    // Applying the two patches one after another reaches the same retrofitted
    // state the composed overlay does.
    let mut sequential_building = unretrofitted_building.clone();
    seed_competing_infiltration_fields(&mut sequential_building);
    let mut sequential_inputs = foundation_inputs();
    apply_post_lut_envelope_patch(
        &first_patch(),
        &mut sequential_building,
        &mut sequential_inputs,
    )
    .expect("the first patch applies");
    let sequential_second_retrofits = apply_post_lut_envelope_patch(
        &second_patch(),
        &mut sequential_building,
        &mut sequential_inputs,
    )
    .expect("the second patch applies");
    assert_close(
        inputs_material_resistance(&sequential_inputs[1]),
        new_wall_r,
        "sequential application matches the composed wall retrofit",
    );
    assert_close(
        sequential_inputs[6].precomputed_rc[0].resistance_m2_k_w,
        door_target,
        "sequential application matches the composed door retrofit",
    );
    let sequential_overhang = sequential_building.windows[0]
        .overhang
        .expect("sequential overhang installs");
    assert_eq!(
        sequential_overhang.depth_m().to_bits(),
        overhang.depth_m().to_bits()
    );
    assert_eq!(
        sequential_overhang.top_offset_m().to_bits(),
        overhang.top_offset_m().to_bits()
    );
    assert_eq!(
        sequential_overhang.height_m().to_bits(),
        overhang.height_m().to_bits()
    );
    assert_eq!(sequential_building.windows[0].height, window.height);
    assert_eq!(
        sequential_building.windows[0]
            .height
            .map(WindowHeight::metres)
            .map(f64::to_bits),
        window.height.map(WindowHeight::metres).map(f64::to_bits),
        "sequential and composed applications agree on the configured aperture height"
    );
    assert_input_bitwise_eq(&sequential_inputs[2], &inputs[2]);
    assert_eq!(
        sequential_second_retrofits[0]
            .1
            .input
            .whole_slab_insulation_r_m2_k_w
            .to_bits(),
        retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
        "sequential slab retrofits reach the composed whole-slab insulation"
    );
    assert_eq!(
        sequential_second_retrofits[0].1.layers.len(),
        retrofit.layers.len()
    );
    for (sequential_layer, composed_layer) in sequential_second_retrofits[0]
        .1
        .layers
        .iter()
        .zip(&retrofit.layers)
    {
        assert_eq!(
            sequential_layer.resistance_m2_k_w.to_bits(),
            composed_layer.resistance_m2_k_w.to_bits()
        );
        assert_eq!(
            sequential_layer.capacitance_kj_m2_k.to_bits(),
            composed_layer.capacitance_kj_m2_k.to_bits()
        );
    }
    assert_input_bitwise_eq(&sequential_inputs[7], &inputs[7]);
    assert_eq!(
        sequential_building.infiltration_ach50,
        building.infiltration_ach50
    );
    assert_eq!(
        sequential_building.infiltration_cfm50,
        building.infiltration_cfm50
    );
    assert_eq!(
        sequential_building.infiltration_ela_cm2,
        building.infiltration_ela_cm2
    );
    assert_eq!(
        sequential_building.infiltration_constant_ach,
        building.infiltration_constant_ach
    );
    assert_eq!(
        sequential_building.infiltration_ach_natural,
        building.infiltration_ach_natural
    );
    assert_eq!(
        sequential_building.infiltration_cfm_natural,
        building.infiltration_cfm_natural
    );

    let (composed_rc, composed_diag) = assemble(&inputs);
    let (sequential_rc, sequential_diag) = assemble(&sequential_inputs);
    assert_eq!(
        sequential_diag.boundaries.len(),
        composed_diag.boundaries.len()
    );
    assert_eq!(
        sequential_diag.reduction_fit_exceedance_count,
        composed_diag.reduction_fit_exceedance_count
    );
    assert_eq!(
        sequential_diag.zone_capacitances_j_k.len(),
        composed_diag.zone_capacitances_j_k.len()
    );
    for (sequential, composed) in sequential_diag
        .zone_capacitances_j_k
        .iter()
        .zip(&composed_diag.zone_capacitances_j_k)
    {
        assert_eq!(sequential.to_bits(), composed.to_bits());
    }
    assert_close(
        sequential_diag.total_ua_w_per_k,
        composed_diag.total_ua_w_per_k,
        "assembled total UA",
    );
    #[cfg(feature = "observe")]
    {
        assert_eq!(
            sequential_diag.default_r_fallback_count,
            composed_diag.default_r_fallback_count
        );
        assert_eq!(
            sequential_diag.min_capacitance_clamp_count,
            composed_diag.min_capacitance_clamp_count
        );
    }
    for (sequential, composed) in sequential_diag
        .boundaries
        .iter()
        .zip(&composed_diag.boundaries)
    {
        assert_eq!(sequential.boundary_idx, composed.boundary_idx);
        assert_eq!(sequential.n_rc_nodes, composed.n_rc_nodes);
        assert_eq!(sequential.path, composed.path);
        assert_eq!(sequential.interior_zone_idx, composed.interior_zone_idx);
        assert_eq!(sequential.exterior_target, composed.exterior_target);
        assert_eq!(sequential.area_m2.to_bits(), composed.area_m2.to_bits());
        assert_eq!(
            sequential.r_film_int_m2_k_w.to_bits(),
            composed.r_film_int_m2_k_w.to_bits()
        );
        assert_eq!(
            sequential.r_film_ext_m2_k_w.to_bits(),
            composed.r_film_ext_m2_k_w.to_bits()
        );
        assert_eq!(
            sequential.interior_emissivity.to_bits(),
            composed.interior_emissivity.to_bits()
        );
        assert_eq!(sequential.ground_driver, composed.ground_driver);
        assert_eq!(
            sequential.capacitance_j_k.to_bits(),
            composed.capacitance_j_k.to_bits()
        );
        assert_close(sequential.ua_w_per_k, composed.ua_w_per_k, "assembled UA");
        assert_close(
            sequential.r_total_m2_k_w,
            composed.r_total_m2_k_w,
            "assembled R total",
        );
        for (left, right, label) in [
            (
                sequential.r_zone_to_inner_m2_k_w,
                composed.r_zone_to_inner_m2_k_w,
                "r_zone_to_inner",
            ),
            (
                sequential.r_outer_half_m2_k_w,
                composed.r_outer_half_m2_k_w,
                "r_outer_half",
            ),
            (
                sequential.r_inner_half_m2_k_w,
                composed.r_inner_half_m2_k_w,
                "r_inner_half",
            ),
        ] {
            match (left, right) {
                (Some(left), Some(right)) => assert_close(left, right, label),
                (None, None) => {}
                _ => panic!("{label} differs between sequential and composed assembly"),
            }
        }
    }
    assert_eq!(
        sequential_rc.node_capacitances.len(),
        composed_rc.node_capacitances.len()
    );
    for (node, composed_capacitance) in &composed_rc.node_capacitances {
        assert_eq!(
            sequential_rc
                .node_capacitances
                .get(node)
                .expect("the sequential assembly keeps every composed node")
                .to_bits(),
            composed_capacitance.to_bits(),
            "assembled node capacitance map matches for node {node:?}"
        );
    }

    // Clearing the overhang after the height override: sequential clearing
    // through a fresh patch must match a composed override -> replace -> clear
    // overlay on a fresh building.
    let clear_patch = EnvelopePatch {
        window_overhang: Some(WindowOverhangPatch {
            depth_m: 0.0,
            top_offset_m: 0.0,
            height_m: None,
        }),
        ..EnvelopePatch::default()
    };
    apply_post_lut_envelope_patch(
        &clear_patch,
        &mut sequential_building,
        &mut sequential_inputs,
    )
    .expect("sequential clear applies");
    let composed_clear = composed_patch()
        .compose(&clear_patch)
        .expect("clear composes onto the composed overlay");
    let mut clear_building = unretrofitted_building.clone();
    seed_competing_infiltration_fields(&mut clear_building);
    let mut clear_inputs = foundation_inputs();
    apply_post_lut_envelope_patch(&composed_clear, &mut clear_building, &mut clear_inputs)
        .expect("composed clear applies");
    assert_eq!(sequential_building.windows[0].overhang, None);
    assert_eq!(clear_building.windows[0].overhang, None);
    assert_eq!(
        sequential_building.windows[0].height,
        Some(WindowHeight::Configured(1.5))
    );
    assert_eq!(
        clear_building.windows[0].height,
        Some(WindowHeight::Configured(1.5))
    );
    assert_eq!(
        sequential_building.windows[0]
            .height
            .map(WindowHeight::metres)
            .map(f64::to_bits),
        clear_building.windows[0]
            .height
            .map(WindowHeight::metres)
            .map(f64::to_bits)
    );
    assert_eq!(
        sequential_building.windows[0].height,
        clear_building.windows[0].height
    );

    // Installing an overhang onto an empty window and replacing an earlier
    // overhang height with a later one agree between sequential and composed
    // application.
    let set_shgc_patch = EnvelopePatch {
        window_shgc: Some(0.3),
        ..EnvelopePatch::default()
    };
    let install_overhang_patch = EnvelopePatch {
        window_overhang: Some(WindowOverhangPatch {
            depth_m: 0.7,
            top_offset_m: 0.15,
            height_m: Some(1.8),
        }),
        ..EnvelopePatch::default()
    };
    let sequential_install = apply_foundation_patches(&[set_shgc_patch, install_overhang_patch]);
    let composed_install_patch = set_shgc_patch
        .compose(&install_overhang_patch)
        .expect("an install patch composes onto a base without an overhang");
    let composed_install = apply_foundation_patches(&[composed_install_patch]);
    assert_eq!(
        composed_install.windows[0], sequential_install.windows[0],
        "installing an overhang onto an empty window must match sequential application"
    );
    assert_eq!(
        composed_install.windows[0].height,
        Some(WindowHeight::Configured(1.8)),
        "the installed overhang's height override must configure the aperture height"
    );

    let replace_height_patch = EnvelopePatch {
        window_overhang: Some(WindowOverhangPatch {
            depth_m: 0.9,
            top_offset_m: 0.2,
            height_m: Some(2.4),
        }),
        ..EnvelopePatch::default()
    };
    let sequential_replace_height =
        apply_foundation_patches(&[install_overhang_patch, replace_height_patch]);
    let composed_replace_height_patch = install_overhang_patch
        .compose(&replace_height_patch)
        .expect("a later overhang height replaces the earlier override");
    let composed_replace_height = apply_foundation_patches(&[composed_replace_height_patch]);
    assert_eq!(
        composed_replace_height.windows[0], sequential_replace_height.windows[0],
        "replacing an overhang height must match sequential application"
    );
    assert_eq!(
        composed_replace_height.windows[0]
            .overhang
            .expect("overhang")
            .height_m()
            .to_bits(),
        2.4f64.to_bits(),
        "the later overhang height must win"
    );
}

fn inputs_material_resistance(input: &BoundaryInput) -> f64 {
    input
        .material_layers
        .iter()
        .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
        .sum::<f64>()
        + input.exterior_extra_r_m2_k_w
}

/// Real before/after `assemble_building_rc` assembly of the unretrofitted and
/// retrofitted boundary RC stacks: the targeted window's assembled
/// conductance matches the analytic expectation built from the U-factor
/// decomposition plus the preserved site-specific outdoor film, while the
/// skylight's own thermal input and local RC diagnostics stay bit-for-bit
/// untouched.
#[test]
fn retrofitted_window_assembly_matches_the_decomposition_and_leaves_the_skylight_untouched() {
    let mut building = foundation_building();
    let mut inputs = foundation_inputs();
    let before = assemble(&inputs);

    apply_post_lut_envelope_patch(&composed_patch(), &mut building, &mut inputs)
        .expect("the composed foundation patch applies");
    let after = assemble(&inputs);

    // The window's assembled RC conductance: the decomposition's glass and
    // interior film in series with the preserved site-specific outdoor film.
    let (r_glass, r_int, _) =
        window_u_factor_decomposition(1.8).expect("the target U-factor decomposes");
    let expected_window_r_total = r_glass + r_int + SITE_OUTDOOR_FILM_R_M2_K_W;
    let window_after = &after.1.boundaries[4];
    assert_close(
        window_after.r_total_m2_k_w,
        expected_window_r_total,
        "the retrofitted window's assembled resistance is the decomposition plus the preserved film",
    );
    assert_close(
        window_after.ua_w_per_k,
        4.0 / expected_window_r_total,
        "the retrofitted window's assembled conductance follows from its resistance",
    );

    // The before assembly carried the unretrofitted window's own resistance:
    // the retrofit genuinely moved the assembled stack.
    let window_before = &before.1.boundaries[4];
    assert_close(
        window_before.r_total_m2_k_w,
        0.3 + INTERIOR_FILM_R_M2_K_W + SITE_OUTDOOR_FILM_R_M2_K_W,
        "the unretrofitted window assembles its own resistance",
    );
    assert!(
        window_after.r_total_m2_k_w != window_before.r_total_m2_k_w,
        "the window retrofit changes the assembled stack"
    );

    // The skylight's thermal input and local RC diagnostics are bit-for-bit
    // untouched by every window field.
    assert_input_bitwise_eq(&inputs[5], &foundation_inputs()[5]);
    assert_boundary_diagnostic_thermally_unchanged(&after.1.boundaries[5], &before.1.boundaries[5]);

    // The untargeted garage roof deck's diagnostics are untouched too.
    assert_boundary_diagnostic_thermally_unchanged(&after.1.boundaries[3], &before.1.boundaries[3]);
}

/// The thermal state remaps across the retrofit's topology change: zone air
/// and every unchanged chain (including chains the retrofit renumbers) copy
/// bit-for-bit, the re-discretized wall chain remaps conservatively with
/// exact First-Law closure inside the Discrete Maximum Principle's bounds,
/// and the global closure is within tolerance.
#[test]
fn thermal_state_remaps_across_the_retrofit_with_bitwise_preservation_and_exact_closure() {
    let mut building = foundation_building();
    let mut inputs = foundation_inputs();
    let (before_rc, before_diagnostics) = assemble(&inputs);
    let old_provenance = thermal_provenance(&before_rc, &before_diagnostics);
    let old_state = fixture_old_state(&old_provenance);

    apply_post_lut_envelope_patch(&composed_patch(), &mut building, &mut inputs)
        .expect("the composed foundation patch applies");
    let (after_rc, after_diagnostics) = assemble(&inputs);
    let new_provenance = thermal_provenance(&after_rc, &after_diagnostics);

    // The retrofit genuinely re-discretizes the material wall: its chain
    // gains sub-nodes and every later chain renumbers, so the remap below
    // exercises both modes.
    fn wall_chain(provenance: &ThermalStateProvenance) -> &BoundaryNodeChain {
        provenance
            .chains
            .iter()
            .find(|chain| chain.boundary_idx == 1)
            .expect("the wall chain has provenance")
    }
    let old_wall_nodes = wall_chain(&old_provenance).nodes.len();
    let new_wall_nodes = wall_chain(&new_provenance).nodes.len();
    assert_ne!(
        old_wall_nodes, new_wall_nodes,
        "the wall_r_mult retrofit changes the wall chain's ISO diurnal discretization"
    );

    let remapped = remap_thermal_state(&old_state, &old_provenance, &new_provenance)
        .expect("the retrofit's topology change remaps");

    // Zone air copies bit-for-bit by zone, at its new row. Both derivations
    // build their slots in zone order, so paired slots share a zone id.
    for (old_slot, new_slot) in old_provenance.zone_air.iter().zip(&new_provenance.zone_air) {
        assert_eq!(old_slot.zone_id, new_slot.zone_id);
        assert_eq!(
            remapped.state[new_slot.state_index].to_bits(),
            old_state[old_slot.state_index].to_bits(),
            "zone {} air must copy bit-for-bit",
            new_slot.zone_id.0
        );
    }

    for new_chain in &new_provenance.chains {
        let old_chain = old_provenance
            .chains
            .iter()
            .find(|chain| chain.boundary_idx == new_chain.boundary_idx)
            .expect("every boundary keeps its chain");
        let new_temps: Vec<f64> = new_chain
            .nodes
            .iter()
            .map(|node| remapped.state[node.state_index])
            .collect();
        let report = &remapped
            .report
            .chains
            .iter()
            .find(|report| report.boundary_idx == new_chain.boundary_idx)
            .expect("every chain reports");
        if new_chain.nodes.len() == old_chain.nodes.len()
            && new_chain
                .nodes
                .iter()
                .zip(&old_chain.nodes)
                .all(|(new, old)| new.capacitance_j_k.to_bits() == old.capacitance_j_k.to_bits())
        {
            // An unchanged chain copies bit-for-bit whatever renumbering the
            // retrofit applied (the slab and door chains follow the wall's
            // re-discretization).
            let old_temps: Vec<f64> = old_chain
                .nodes
                .iter()
                .map(|node| old_state[node.state_index])
                .collect();
            for (actual, expected) in new_temps.iter().zip(&old_temps) {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "boundary {} unchanged chain must copy bit-for-bit across renumbering",
                    new_chain.boundary_idx
                );
            }
            assert_eq!(report.mode, ChainRemapMode::BitwiseCopy);
        } else {
            // The re-discretized wall chain: conservative MUSCL remap with
            // exact First-Law closure and no overshoot beyond the old chain's
            // states and anchors.
            assert_eq!(
                report.mode,
                ChainRemapMode::MusclRemap,
                "boundary {} must remap conservatively",
                new_chain.boundary_idx
            );
            assert!(
                report.energy_closure.is_within_tolerance(),
                "boundary {} must close exactly: {report:?}",
                new_chain.boundary_idx
            );
            let mut lower = old_chain
                .nodes
                .iter()
                .map(|node| old_state[node.state_index])
                .collect::<Vec<_>>();
            let mut upper = lower.clone();
            if let Some(start) = old_chain.start_anchor_temp_c {
                lower.push(start);
                upper.push(start);
            }
            if let Some(end) = old_chain.end_anchor_temp_c {
                lower.push(end);
                upper.push(end);
            }
            let lower_bound = lower
                .iter()
                .copied()
                .min_by(f64::total_cmp)
                .expect("bounds");
            let upper_bound = upper
                .iter()
                .copied()
                .max_by(f64::total_cmp)
                .expect("bounds");
            for &temperature in &new_temps {
                assert!(
                    lower_bound <= temperature && temperature <= upper_bound,
                    "boundary {}: remapped temperature {temperature} C overshoots the old \
                     chain's states and anchors",
                    new_chain.boundary_idx
                );
            }
        }
    }

    assert!(
        remapped.report.global_energy_closure.is_within_tolerance(),
        "the whole layout must close exactly: {:?}",
        remapped.report.global_energy_closure
    );
}

/// An invalid chain transition offered to the remap fails closed with a typed
/// error instead of corrupting state: a chain claiming destroyed thermal mass
/// is rejected, and so is an empty transition of a populated chain.
#[test]
fn thermal_remap_fails_closed_on_an_invalid_chain_transition() {
    let inputs = foundation_inputs();
    let (rc, diagnostics) = assemble(&inputs);
    let provenance = thermal_provenance(&rc, &diagnostics);
    let state = fixture_old_state(&provenance);

    let old_chain = &provenance.chains[0];
    let old_temps: Vec<f64> = old_chain
        .nodes
        .iter()
        .map(|node| state[node.state_index])
        .collect();

    // A retrofit that destroys physical thermal mass: the new chain's total
    // capacitance no longer explains the old chain's.
    let mut mass_destroying = old_chain.clone();
    for node in &mut mass_destroying.nodes {
        node.capacitance_j_k *= 0.5;
    }
    let error = remap_boundary_chain(old_chain, &old_temps, &mass_destroying)
        .expect_err("a capacitance-destroying transition must fail closed");
    assert!(
        matches!(error, ThermalRemapError::CapacitanceMismatch { .. }),
        "the mismatch is typed: {error}"
    );

    // A chain that lost every node: 1 -> 0 has nothing to preserve into.
    let mut emptied = old_chain.clone();
    emptied.nodes.clear();
    let error = remap_boundary_chain(old_chain, &old_temps, &emptied)
        .expect_err("a 1 -> 0 transition must fail closed");
    assert!(
        matches!(error, ThermalRemapError::EmptyChain { .. }),
        "the empty transition is typed: {error}"
    );
}

/// A neutral patch short-circuits without touching the building, its boundary
/// inputs, or the assembled RC network: rebuilding from the neutral pass
/// reproduces the unretrofitted assembly bit-for-bit.
#[test]
fn neutral_patch_short_circuits_the_building_its_inputs_and_the_assembled_rc() {
    let mut building = foundation_building();
    seed_competing_infiltration_fields(&mut building);
    let mut inputs = foundation_inputs();
    let unretrofitted_building = building.clone();
    let unretrofitted_inputs = inputs.clone();
    let (before_rc, before_diagnostics) = assemble(&inputs);

    let neutral = EnvelopePatch {
        attic_r_add_m2_k_w: Some(0.0),
        wall_r_mult: Some(1.0),
        floor_r_add_m2_k_w: Some(0.0),
        ..EnvelopePatch::default()
    };
    assert!(
        neutral.is_no_op(),
        "the all-neutral fields are a no-op patch"
    );
    let retrofits = apply_post_lut_envelope_patch(&neutral, &mut building, &mut inputs)
        .expect("a neutral patch short-circuits");
    assert!(
        retrofits.is_empty(),
        "a neutral patch resolves no retrofits"
    );
    assert_eq!(building, unretrofitted_building);
    for (actual, expected) in inputs.iter().zip(&unretrofitted_inputs) {
        assert_input_bitwise_eq(actual, expected);
    }

    // Rebuilding from the untouched inputs reproduces the assembly exactly.
    let (after_rc, after_diagnostics) = assemble(&inputs);
    assert_eq!(
        after_rc.zone_state_rows, before_rc.zone_state_rows,
        "the neutral pass leaves the zone rows untouched"
    );
    assert_eq!(after_rc.internal_node_order, before_rc.internal_node_order);
    for (before_node, capacitance) in &before_rc.node_capacitances {
        assert_eq!(
            after_rc.node_capacitances[before_node].to_bits(),
            capacitance.to_bits(),
            "the neutral pass leaves every node capacitance untouched"
        );
    }
    for (before_matrix, after_matrix) in [
        (&before_rc.a_c, &after_rc.a_c),
        (&before_rc.b_ext, &after_rc.b_ext),
    ] {
        assert_eq!(before_matrix.nrows(), after_matrix.nrows());
        assert_eq!(before_matrix.ncols(), after_matrix.ncols());
        for (before, after) in before_matrix.iter().zip(after_matrix.iter()) {
            assert_eq!(
                before.to_bits(),
                after.to_bits(),
                "the neutral pass leaves the assembled matrices bit-for-bit untouched"
            );
        }
    }
    for (before, after) in before_diagnostics
        .boundaries
        .iter()
        .zip(&after_diagnostics.boundaries)
    {
        assert_boundary_diagnostic_thermally_unchanged(after, before);
    }
}

// -- Thermal-epoch guards over real assembled dwellings -----------------------

/// A real assembled dwelling config from the shipped HPXML fixtures.
fn base_xml_config(bldg_id: i64, hpxml_file: &str) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("tests/fixtures/hpxml/ochre_samples")
                .join(hpxml_file),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        zone_manifest: None,
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
                    .expect("valid start time"),
                duration: Duration::hours(1),
                time_res: Duration::seconds(60),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            bldg_id,
            None,
        ),
    }
}

/// A real assembled dwelling's observation plan carries the selective
/// thermal-epoch guard: a mass-node-binding plan stamps its build epoch and
/// fails closed once the topology advances, while a zone, equipment, power,
/// and weather plan stays valid at every epoch however it is restamped.
#[test]
fn dwelling_observation_plans_guard_the_thermal_epoch_selectively() {
    let dwelling =
        Dwelling::from_config(base_xml_config(1, "base.xml")).expect("the base dwelling assembles");

    let mass_node_ids = dwelling.thermal_solver().mass_node_ids();
    assert!(
        !mass_node_ids.is_empty(),
        "the assembled dwelling carries RC thermal mass nodes"
    );
    let mass_field = format!("mass_node_temp[{}]", mass_node_ids[0].0);
    // The equipment and heat-flow channels the epoch-independent plan reads,
    // named from the dwelling's own telemetry.
    let equipment_name = dwelling
        .telemetry()
        .expect("the dwelling's telemetry builds")
        .equipment_names[0]
        .clone();
    let fields: Vec<String> = vec![
        "zone_temp[Indoor]".to_string(),
        "outdoor_temp".to_string(),
        "total_power_w".to_string(),
        format!("equipment_power[{equipment_name}]"),
        "heat_flow[wall]".to_string(),
        mass_field,
    ];

    let mass_node_plan = dwelling
        .observation_plan(&fields)
        .expect("every field resolves on the assembled dwelling");
    assert!(mass_node_plan.binds_mass_node_temp());
    assert_eq!(
        mass_node_plan.required_thermal_epoch(),
        Some(0),
        "a mass-node plan stamps the as-assembled epoch at build"
    );
    mass_node_plan
        .check_thermal_epoch(0)
        .expect("the plan matches the epoch it was stamped at");
    let error = mass_node_plan
        .check_thermal_epoch(1)
        .expect_err("a mass-node plan must fail closed once the topology advances");
    assert!(
        matches!(error, HaresError::Control(_)),
        "the mismatch is a control error: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("thermal epoch 0") && message.contains("epoch 1"),
        "the error names the required and current epochs: {message}"
    );

    // Deliberate rebinding after a patch: the restamped epoch is checked.
    let rebound = mass_node_plan.with_thermal_epoch(7);
    assert_eq!(rebound.required_thermal_epoch(), Some(7));
    rebound
        .check_thermal_epoch(7)
        .expect("the restamped epoch matches");
    assert!(
        rebound.check_thermal_epoch(0).is_err(),
        "an older topology must still fail the restamped plan"
    );

    // A plan reading only zone, equipment, power, weather, and heat-flow
    // channels stamps nothing and passes at every epoch however it is
    // restamped.
    let zone_fields: Vec<String> = fields[..fields.len() - 1].to_vec();
    let zone_plan = dwelling
        .observation_plan(&zone_fields)
        .expect("the zone fields resolve");
    assert!(!zone_plan.binds_mass_node_temp());
    assert_eq!(zone_plan.required_thermal_epoch(), None);
    zone_plan
        .check_thermal_epoch(7)
        .expect("a mass-free plan is epoch-independent");
    let restamped = zone_plan.with_thermal_epoch(7);
    assert_eq!(
        restamped.required_thermal_epoch(),
        None,
        "restamping a mass-free plan stays unstamped"
    );
}

/// A heterogeneous fleet's shared observation layout under
/// `MissingFieldPolicy::NaN` fails closed only when a mass-node-bound home's
/// thermal topology advances: the unbound home passes at any epoch, and the
/// fleet error names the mismatched dwelling index.
#[test]
fn fleet_observation_plan_guard_is_selective_across_a_heterogeneous_roster() {
    // The garage home's larger shell resolves more RC mass nodes than the
    // base home, so its highest node id is a mass-node field the base home
    // does not carry: the NaN policy plans it as the placeholder there.
    let (fleet, build_errors) = SteppableFleet::from_configs(
        vec![
            base_xml_config(11, "base-enclosure-garage.xml"),
            base_xml_config(12, "base.xml"),
        ],
        1,
    )
    .expect("the heterogeneous fleet builds");
    assert!(
        build_errors.is_empty(),
        "every config builds: {build_errors:?}"
    );

    let garage_max_mass_id = fleet
        .telemetry(0)
        .expect("the garage home's telemetry builds")
        .mass_node_temperatures
        .iter()
        .map(|(node_id, _)| node_id.0)
        .max()
        .expect("the garage home carries RC thermal mass nodes");
    let base_mass_ids: Vec<u32> = fleet
        .telemetry(1)
        .expect("the base home's telemetry builds")
        .mass_node_temperatures
        .iter()
        .map(|(node_id, _)| node_id.0)
        .collect();
    assert!(
        !base_mass_ids.contains(&garage_max_mass_id),
        "the fixture premise: the garage home's highest mass node {} is absent from the base home",
        garage_max_mass_id
    );

    let fields = vec![
        "zone_temp[Indoor]".to_string(),
        format!("mass_node_temp[{garage_max_mass_id}]"),
        "total_power_w".to_string(),
    ];
    let plan = fleet
        .observation_plan(&fields)
        .expect("the shared layout compiles across the roster");
    let batch = plan.batch().clone();
    assert!(batch.has_thermal_epoch_guard());
    let epochs = batch.required_thermal_epochs();
    assert_eq!(
        epochs,
        vec![Some(0), None],
        "the mass-node-bound home stamps its epoch; the home whose field took the \
         placeholder stamps nothing"
    );

    // Advancing only the unbound home's epoch leaves the fleet check green.
    batch
        .check_thermal_epochs(&[0, 999])
        .expect("an unbound home passes at any epoch");
    // Advancing the bound home fails closed, naming the dwelling index.
    let error = batch
        .check_thermal_epochs(&[1, 0])
        .expect_err("a bound home whose topology advanced must fail the fleet check");
    assert!(
        matches!(
            error,
            FleetError::ObservationThermalEpochMismatch {
                index: 0,
                bldg_id: 11,
                required_epoch: 0,
                current_epoch: 1,
            }
        ),
        "the mismatch names the roster index, bldg_id, and epochs: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("dwelling 11 at index 0") && message.contains("epoch 1"),
        "the error names the mismatched dwelling and epochs: {message}"
    );

    // A slice that does not cover the roster fails closed.
    assert!(
        batch.check_thermal_epochs(&[0]).is_err(),
        "a short epoch slice must fail closed"
    );

    // Deliberate rebinding through the fleet-stamped plan itself restamps
    // only the bound home; the unbound home stays unstamped whatever its
    // slice entry says.
    let rebound = plan
        .with_thermal_epochs(&[3, 9])
        .expect("the restamp slice matches the roster");
    assert_eq!(rebound.required_thermal_epochs(), vec![Some(3), None]);
    rebound
        .check_thermal_epochs(&[3, 5])
        .expect("the unbound home still passes at any epoch");
    assert!(
        rebound.check_thermal_epochs(&[2, 5]).is_err(),
        "the restamped bound home still fails an older topology"
    );
}
