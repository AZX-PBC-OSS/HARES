//! The opaque-R precedence's acceptance (the numeric-fixes ledger's
//! opaque-R precedence entry): a declared `AssemblyEffectiveRValue` sets the resistance of the
//! LUT layers it selects. Every layer resistance of the matched row is
//! scaled by `k = (declared R - standard films) / sum(row layer
//! resistances)` so the layers plus the standard films equal the
//! declared R in the convention the declaration and the row selection
//! speak, the row's capacitances (its mass) are kept on bits, and the row
//! selection is unchanged, so a declared R between rows moves the
//! resolved resistance instead of stepping between rows. A declared R at
//! or below the standard film sum leaves no material resistance and is
//! a construction error. Slabs (ISO 13370), explicit material layers and
//! boundaries without a declared R are unchanged. The read-back names the
//! winning source.

use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings, RValueSource, ResolvedBoundary,
    ResolvedModel,
};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ReportSpec, Selection, SimulationConfig,
    SiteLocationOverride, WeatherInput,
};
use hares_physics::units::r_value_ip_to_si;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

#[path = "../../../tests/support/temp_file.rs"]
mod temp_file;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config(duration_s: i64, step_s: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .single()
            .expect("start"),
        duration: Duration::seconds(duration_s),
        time_res: Duration::seconds(step_s),
        reports: vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: Destination::Memory,
        }],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
    }
}

/// The ochre-samples home: `tests/fixtures/hpxml/ochre_samples/base.xml`,
/// the Denver weather, the BEopt schedule, the repo's defaults tree, with
/// an optional `envelope` override map.
fn base_xml_config(duration_s: i64, scales: Option<(f64, f64)>) -> DwellingConfig {
    let overrides = scales.map(|(opaque_r_scale, thermal_mass_scale)| {
        serde_json::json!({"envelope": {"opaque_r_scale": opaque_r_scale, "thermal_mass_scale": thermal_mass_scale}})
    });
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(duration_s, 900),
            overrides,
            bldg_id: 1,
            patches: None,
        },
    }
}

fn resolved_for(config: DwellingConfig) -> ResolvedModel {
    DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect("the blueprint validates")
}

fn boundary<'a>(model: &'a ResolvedModel, id: &str) -> &'a ResolvedBoundary {
    model
        .boundaries
        .iter()
        .find(|b| b.id == id)
        .unwrap_or_else(|| panic!("the read-back carries '{id}'"))
}

/// Wall1's declaration: `AssemblyEffectiveRValue` 23.0 (IP), a WoodStud
/// wall with a wood siding finish and no insulation description, matched
/// to an envelope LUT row.
const WALL1_DECLARED_R_IP: f64 = 23.0;
const WALL1_CONSTRUCTION: &str = "WoodStud";
const WALL1_FINISH: &str = "wood siding";

/// The matched LUT row for Wall1's filters at a declared R: the row's
/// boundary type string, its raw layers (resistance, capacitance) as the
/// materials CSV carries them, and the OpenStudio-HPXML standard film sum
/// the declared R is measured against.
struct Wall1Row {
    matched_type: String,
    films_m2k_w: f64,
    layers: Vec<(f64, f64)>,
}

fn wall1_standard_films() -> f64 {
    use hares_physics::film_coefficients::{
        AirFilmBoundaryType, StandardAirFilmBoundary, standard_combined_air_film_r,
    };
    standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type: AirFilmBoundaryType::Wall,
        tilt_deg: 90.0,
        floor_or_ceiling: None,
        exterior_adjacent: true,
    })
}

fn wall1_row(r_ip: f64) -> Wall1Row {
    let store = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    let lut = store
        .envelope_lut()
        .expect("the defaults tree carries the envelope LUT");
    use hares_input::hpxml::{BoundaryType, ZoneType};
    let name = lut
        .resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        )
        .expect("the wall's LUT name resolves");
    let films = wall1_standard_films();
    let result = lut
        .lookup_with_standard_films(
            name,
            hares_input::EnvelopeLookupFilters {
                construction_type: Some(WALL1_CONSTRUCTION),
                finish_type: Some(WALL1_FINISH),
                insulation_details: None,
            },
            Some(r_value_ip_to_si(r_ip)),
            films,
            hares_input::LutFilterPolicy::FailClosed,
        )
        .expect("Wall1's filters match a LUT row");
    Wall1Row {
        matched_type: result.provenance.row.boundary_type.clone(),
        films_m2k_w: films,
        layers: result
            .layers
            .iter()
            .map(|l| (l.resistance_m2_k_w, l.capacitance_kj_m2_k))
            .collect(),
    }
}

/// `base.xml` with Wall1's declared R replaced by the IP value, written to
/// the test's own temporary directory; the other declarations (the roof,
/// the rim joist, the attic gable wall, the ceiling) are untouched.
fn config_with_wall1_r(r_ip: f64, duration_s: i64) -> (tempfile::TempDir, DwellingConfig) {
    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let anchor = "id='Wall1Insulation'/>";
    // The fixture's own text pins Wall1 at 23.0 IP (the shortest
    // round-trip spelling of {WALL1_DECLARED_R_IP} would drop the ".0").
    let needle =
        format!("{anchor}\n              <AssemblyEffectiveRValue>23.0</AssemblyEffectiveRValue>");
    let replacement = format!(
        "{anchor}\n              <AssemblyEffectiveRValue>{r_ip}</AssemblyEffectiveRValue>"
    );
    assert_eq!(
        original.matches(&needle).count(),
        1,
        "the fixture pins Wall1's declared R at {WALL1_DECLARED_R_IP} IP"
    );
    let edited = original.replace(&needle, &replacement);
    let (dir, path) = temp_file::temp_file("base-wall1-r.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    let mut config = base_xml_config(duration_s, None);
    config.hpxml = InputSource::Path(path);
    (dir, config)
}

/// Every resolved layer resistance of Wall1 is the matched row's times
/// `k = (declared R - standard films) / sum(row layer resistances)`, the
/// layers plus the standard films equal the declared R in SI, and every
/// capacitance equals the row's on bits. The read-back names the declared
/// assembly R the winning source.
#[test]
fn assembly_r_distributes_across_lut_layers_uniformly() {
    let model = resolved_for(base_xml_config(24 * 3600, None));
    let wall1 = boundary(&model, "Wall1");
    let row = wall1_row(WALL1_DECLARED_R_IP);
    assert_eq!(
        wall1.layers.len(),
        row.layers.len(),
        "row {}: every layer of the row resolves",
        row.matched_type
    );
    let row_sum: f64 = row.layers.iter().map(|(r, _)| r).sum();
    let declared = r_value_ip_to_si(WALL1_DECLARED_R_IP);
    let k = (declared - row.films_m2k_w) / row_sum;
    for (index, ((row_r, row_c), layer)) in row.layers.iter().zip(&wall1.layers).enumerate() {
        assert_eq!(
            layer.r_m2k_w.to_bits(),
            (row_r * k).to_bits(),
            "layer {index}: the resistance is the row's times k"
        );
        assert_eq!(
            layer.c_j_m2k.to_bits(),
            (row_c * 1000.0).to_bits(),
            "layer {index}: the capacitance is the row's, on bits"
        );
    }
    let layer_sum: f64 = wall1.layers.iter().map(|l| l.r_m2k_w).sum();
    let total = layer_sum + row.films_m2k_w;
    let relative = (total - declared).abs() / declared;
    assert!(
        relative < 1e-12,
        "the layers plus the standard films equal the declared R: {total} vs {declared} (relative {relative:.3e})"
    );
    assert_eq!(
        wall1.r_source,
        RValueSource::DeclaredAssemblyR,
        "the read-back names the declared assembly R the winning source"
    );
}

/// Two declared R values that select the same row as 23.0 (22.5 and 23.5)
/// give different resolved resistances and equal capacitances: the
/// declared R is continuous between rows, not a staircase.
#[test]
fn declared_r_between_rows_moves_the_resolved_resistance() {
    let reference_row = wall1_row(WALL1_DECLARED_R_IP);
    for r_ip in [22.5, 23.5] {
        let row = wall1_row(r_ip);
        assert_eq!(
            row.matched_type, reference_row.matched_type,
            "{r_ip} IP selects the same row"
        );
    }
    let reference = resolved_for(base_xml_config(24 * 3600, None));
    let reference_wall1 = boundary(&reference, "Wall1");
    for r_ip in [22.5, 23.5] {
        let (dir, config) = config_with_wall1_r(r_ip, 24 * 3600);
        let model = resolved_for(config);
        drop(dir);
        let wall1 = boundary(&model, "Wall1");
        assert_eq!(
            wall1.layers.len(),
            reference_wall1.layers.len(),
            "{r_ip} IP: the row's layer count is unchanged"
        );
        for (index, (reference_layer, layer)) in
            reference_wall1.layers.iter().zip(&wall1.layers).enumerate()
        {
            assert_eq!(
                layer.c_j_m2k.to_bits(),
                reference_layer.c_j_m2k.to_bits(),
                "{r_ip} IP: layer {index}'s capacitance is the same row's, on bits"
            );
            assert_ne!(
                layer.r_m2k_w.to_bits(),
                reference_layer.r_m2k_w.to_bits(),
                "{r_ip} IP: layer {index}'s resistance moves off the 23.0 IP one"
            );
        }
    }
}

/// A declared R at or below the standard film sum leaves no material
/// resistance: construction fails naming the boundary, the declared R and
/// the film sum, rather than clamping and scaling the LUT layers to
/// almost no resistance without a word.
#[test]
fn declared_r_at_or_below_the_films_is_an_error() {
    let row = wall1_row(WALL1_DECLARED_R_IP);
    let films = row.films_m2k_w;
    let film_ip = films / r_value_ip_to_si(1.0);
    let ip = (film_ip * 100.0).floor() / 100.0;
    let si = r_value_ip_to_si(ip);
    assert!(
        si <= films,
        "the test's rounded-down IP value converts at or below the film sum: {si} vs {films}"
    );
    let (dir, config) = config_with_wall1_r(ip, 24 * 3600);
    let err = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect_err("the declared R leaves no material resistance");
    drop(dir);
    let message = err.to_string();
    assert!(
        message.contains("Wall1"),
        "the error names the boundary: {message}"
    );
    assert!(
        message.contains(&format!("{si}")),
        "the error names the declared R: {message}"
    );
    assert!(
        message.contains(&format!("{films}")),
        "the error names the film sum: {message}"
    );
}

/// The declared R and the calibration scales compose in one order: the
/// row's layers take k first, then the scales, so every layer resistance
/// is the row's times k times 1.25 and every capacitance the row's.
#[test]
fn assembly_r_and_opaque_r_scale_compose() {
    let model = resolved_for(base_xml_config(24 * 3600, Some((1.25, 1.0))));
    let wall1 = boundary(&model, "Wall1");
    let row = wall1_row(WALL1_DECLARED_R_IP);
    let row_sum: f64 = row.layers.iter().map(|(r, _)| r).sum();
    let declared = r_value_ip_to_si(WALL1_DECLARED_R_IP);
    let k = (declared - row.films_m2k_w) / row_sum;
    assert_eq!(
        wall1.layers.len(),
        row.layers.len(),
        "the scaled run resolves the same row's layers"
    );
    for (index, ((row_r, row_c), layer)) in row.layers.iter().zip(&wall1.layers).enumerate() {
        assert_eq!(
            layer.r_m2k_w.to_bits(),
            (row_r * k * 1.25).to_bits(),
            "layer {index}: the resistance is the row's times k times the scale"
        );
        assert_eq!(
            layer.c_j_m2k.to_bits(),
            (row_c * 1000.0).to_bits(),
            "layer {index}: the capacitance is the row's, on bits"
        );
    }
    assert_eq!(
        wall1.r_source,
        RValueSource::DeclaredAssemblyR,
        "the composed run's winning source is still the declared assembly R"
    );
}

/// base.xml's slab resolves through the ISO 13370 ground model, with no
/// construction layer list and the ISO source named as the winning source.
#[test]
fn slab_resolves_through_iso13370_ground_model() {
    let model = resolved_for(base_xml_config(24 * 3600, None));
    let slab = boundary(&model, "Slab1");
    assert!(
        slab.layers.is_empty(),
        "the ISO 13370 slab reports no layers"
    );
    assert_eq!(
        slab.r_effective_m2k_w.to_bits(),
        SLAB_ISO_R_BITS,
        "the slab's effective R is the ISO 13370 zone-to-ground total, on bits"
    );
    assert_eq!(
        slab.c_j_k.to_bits(),
        SLAB_ISO_C_BITS,
        "the slab's capacitance is the concrete mass, on bits"
    );
    assert_eq!(
        slab.r_source,
        RValueSource::SlabIso13370,
        "the slab's winning source is the ISO 13370 ground model"
    );
    assert_eq!(slab.r_source.label(), "ISO 13370 slab");
}

/// Assemble one real dwelling and check its StarMesh ground boundaries against
/// the connected slab and wall group's independent ISO 13370 calculation.
fn assert_ground_group_matches_iso(config: DwellingConfig) {
    use hares_physics::ground::{
        FoundationWallGroundSpec, FoundationWallGroupInput, SlabGroundInput,
        iso13370_foundation_wall_group_periodic, iso13370_slab_ground,
    };

    let InputSource::Path(path) = &config.hpxml else {
        panic!("the ground-group fixture uses an HPXML path")
    };
    let building = hares_input::parse_hpxml(path).expect("the HPXML parses");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let first_wall = building
        .boundaries
        .iter()
        .find(|b| {
            b.boundary_type == hares_input::hpxml::BoundaryType::FoundationWall
                && b.exterior_zone == Some(hares_input::hpxml::ZoneType::Ground)
                && b.area_m2 > 0.0
        })
        .expect("the fixture has a ground wall");
    let space = first_wall
        .foundation_wall_spec
        .as_ref()
        .and_then(|spec| spec.connected_space.as_ref())
        .expect("the parsed wall carries its HPXML space");
    let slab = building
        .boundaries
        .iter()
        .find(|b| {
            b.boundary_type == hares_input::hpxml::BoundaryType::Slab
                && b.slab_spec
                    .as_ref()
                    .and_then(|spec| spec.connected_space.as_ref())
                    == Some(space)
        })
        .expect("the connected slab resolves by HPXML space");
    let slab_spec = slab.slab_spec.as_ref().expect("the slab has a typed spec");
    assert_eq!(slab_spec.perimeter_insulation_r_m2_k_w, 0.0);
    assert_eq!(slab_spec.under_slab_insulation_r_m2_k_w, 0.0);
    assert_eq!(slab_spec.exterior_horizontal_insulation_r_m2_k_w, 0.0);
    let slab_thermal = iso13370_slab_ground(&SlabGroundInput {
        area_m2: slab.area_m2,
        exposed_perimeter_m: slab_spec.exposed_perimeter_m,
        burial_depth_m: slab_spec.burial_depth_m,
        soil_conductivity_w_m_k: building.soil_conductivity_w_m_k,
        soil_diffusivity_m2_per_day: building.soil_diffusivity_m2_per_day,
        wall_thickness_m: slab_spec.wall_thickness_m,
        slab_thickness_m: slab_spec.thickness_m,
        carpet_fraction: slab_spec.carpet_fraction,
        carpet_r_m2_k_w: slab_spec.carpet_r_m2_k_w,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    })
    .expect("the connected slab input is valid");
    let walls: Vec<_> = building
        .boundaries
        .iter()
        .filter(|b| {
            b.boundary_type == hares_input::hpxml::BoundaryType::FoundationWall
                && b.exterior_zone == Some(hares_input::hpxml::ZoneType::Ground)
                && b.area_m2 > 0.0
                && b.foundation_wall_spec
                    .as_ref()
                    .and_then(|spec| spec.connected_space.as_ref())
                    == Some(space)
        })
        .collect();
    let members: Vec<_> = walls
        .iter()
        .map(|wall| FoundationWallGroundSpec {
            area_m2: wall.area_m2,
            r_wall_m2_k_w: wall
                .foundation_wall_spec
                .as_ref()
                .expect("the wall has a typed spec")
                .r_wall_m2_k_w(),
            connected_slab_d_t_m: Some(slab_thermal.d_t_m),
        })
        .collect();
    let member_burial_depths_m: Vec<_> = walls
        .iter()
        .map(|wall| {
            wall.foundation_wall_spec
                .as_ref()
                .expect("the wall has a typed spec")
                .depth_below_grade_m
        })
        .collect();
    let expected = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &member_burial_depths_m,
        exposed_perimeter_m: Some(slab_spec.exposed_perimeter_m),
        burial_depth_m: slab_spec.burial_depth_m,
        soil_conductivity_w_m_k: building.soil_conductivity_w_m_k,
        soil_diffusivity_m2_per_day: building.soil_diffusivity_m2_per_day,
    })
    .expect("the wall group input is valid");

    let resolved_slab = boundary(dwelling.resolved_model(), &slab.id);
    assert!((resolved_slab.r_effective_m2k_w - slab_thermal.r_total_m2_k_w).abs() < 1e-12);
    let mut actual_h_g = resolved_slab.area_m2 / resolved_slab.r_effective_m2k_w;
    for (wall, member) in walls.iter().zip(&expected.members) {
        let resolved = boundary(dwelling.resolved_model(), &wall.id);
        let expected_r = 1.0 / member.steady_state.u_bw_w_m2_k;
        assert!(
            (resolved.r_effective_m2k_w - expected_r).abs() < 1e-12,
            "{}: StarMesh resistance does not match ISO U_bw",
            wall.id
        );
        actual_h_g += resolved.area_m2 / resolved.r_effective_m2k_w;
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            let wall_idx = building
                .boundaries
                .iter()
                .position(|b| b.id == wall.id)
                .expect("the wall index resolves");
            let diagnostic = &dwelling.envelope_diagnostics().boundaries[wall_idx];
            assert!(
                (diagnostic.ua_w_per_k - wall.area_m2 * member.steady_state.u_bw_w_m2_k).abs()
                    < 1e-9,
                "{}: StarMesh conductance does not match A_bg * U_bw",
                wall.id
            );
            assert!(
                (diagnostic.foundation_depth_m - expected.effective_ground_depth_m).abs() < 1e-12,
                "{}: the group periodic depth does not match ISO Annex H",
                wall.id
            );
        }
    }
    let expected_h_g = slab_thermal.h_ss_w_per_k + expected.h_ss_group_w_per_k;
    assert!(
        (actual_h_g - expected_h_g).abs() < 1e-9,
        "whole-basement H_g is not additive: {actual_h_g} vs {expected_h_g}"
    );
}

/// The real StarMesh assembly matches each wall's ISO steady-state conductance
/// and the whole basement's single periodic group, for one and six wall groups.
#[test]
fn star_mesh_foundation_walls_match_the_iso_ground_group() {
    assert_ground_group_matches_iso(base_xml_config(24 * 3600, None));
    let dir = project_root().join("tests/fixtures/parity/resstock_bldg0112631_24h");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(dir.join("building.xml"));
    config.schedule = Some(InputSource::Path(dir.join("schedule.csv")));
    config.weather = WeatherInput::Path(dir.join("weather.epw"));
    assert_ground_group_matches_iso(config);
}

/// base.xml's ground-coupled foundation wall resolves through the ISO 13370
/// model, its above-grade sibling carries real material layers, and the
/// multi-wall parity fixture's ground walls all take the same ISO path (one
/// group periodic term per basement).
#[test]
fn ground_foundation_wall_resolves_through_iso13370_ground_model() {
    let dwelling =
        Dwelling::from_config(base_xml_config(24 * 3600, None)).expect("the base dwelling builds");
    let model = dwelling.resolved_model();
    let wall = boundary(model, "FoundationWall1");
    assert_eq!(
        wall.r_source,
        RValueSource::FoundationWallIso13370,
        "the below-grade wall resolves through the ISO 13370 ground model"
    );
    assert_eq!(wall.r_source.label(), "ISO 13370 foundation wall");
    assert!(
        wall.layers.is_empty(),
        "the ISO wall reports its zone-to-ground resistance as a whole"
    );
    assert!(wall.r_effective_m2k_w > 0.0);
    let above = boundary(model, "FoundationWall1__above_grade");
    assert!(
        !above.layers.is_empty(),
        "the above-grade strip carries its real material layers"
    );
    assert_eq!(
        above.r_source,
        RValueSource::MaterialLayers,
        "the above-grade strip reports its typed material layers"
    );
    assert!(
        above.films_m2k_w > wall.films_m2k_w,
        "the above-grade strip carries an outdoor exterior film the ground wall does not"
    );
    let building = hares_input::parse_hpxml(
        &project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("base.xml parses");
    let above_idx = building
        .boundaries
        .iter()
        .position(|b| b.id == "FoundationWall1__above_grade")
        .expect("the sibling boundary index resolves") as u32;
    let exterior = dwelling
        .thermal_solver()
        .config()
        .exterior_surfaces
        .iter()
        .find(|surface| surface.surface_id == above_idx)
        .expect("the sibling is registered for outdoor solar and longwave exchange");
    assert!(exterior.absorptance > 0.0);
    assert!(exterior.emissivity > 0.0);

    // The six-wall parity fixture's ground walls all resolve through ISO.
    let dir = project_root().join("tests/fixtures/parity/resstock_bldg0112631_24h");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(dir.join("building.xml"));
    config.schedule = Some(InputSource::Path(dir.join("schedule.csv")));
    config.weather = WeatherInput::Path(dir.join("weather.epw"));
    let model = resolved_for(config);
    let iso_walls: Vec<&ResolvedBoundary> = model
        .boundaries
        .iter()
        .filter(|b| b.r_source == RValueSource::FoundationWallIso13370)
        .collect();
    assert!(
        iso_walls.len() >= 2,
        "the parity fixture has multiple ground walls, got {}",
        iso_walls.len()
    );
    assert!(
        iso_walls
            .iter()
            .all(|b| b.r_effective_m2k_w > 0.0 && b.layers.is_empty()),
        "every ground wall reports a positive ISO zone-to-ground resistance"
    );
}

/// A slab in another HPXML space does not join the conditioned basement's
/// ground group merely because both spaces merge into the conditioned zone.
#[test]
fn unrelated_conditioned_slab_does_not_change_the_basement_ground_model() {
    let baseline = Dwelling::from_config(base_xml_config(24 * 3600, None))
        .expect("the baseline dwelling builds");
    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let living_slab = "<Slab><SystemIdentifier id='LivingSlab'/>\
                       <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
                       <Area>400.0</Area><ExposedPerimeter>40.0</ExposedPerimeter>\
                       </Slab>";
    let edited = original.replace("</Slabs>", &format!("{living_slab}</Slabs>"));
    let (dir, path) = temp_file::temp_file("separate-conditioned-slabs.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path);
    let with_living_slab = Dwelling::from_config(config).expect("the edited dwelling builds");

    let baseline_wall = boundary(baseline.resolved_model(), "FoundationWall1");
    let edited_wall = boundary(with_living_slab.resolved_model(), "FoundationWall1");
    assert_eq!(
        edited_wall.r_effective_m2k_w.to_bits(),
        baseline_wall.r_effective_m2k_w.to_bits(),
        "the unrelated slab must not change the wall's steady-state ISO resistance"
    );
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    {
        let wall_idx = hares_input::parse_hpxml(
            &project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        )
        .expect("base.xml parses")
        .boundaries
        .iter()
        .position(|b| b.id == "FoundationWall1")
        .expect("the wall index resolves");
        assert_eq!(
            with_living_slab.envelope_diagnostics().boundaries[wall_idx]
                .foundation_depth_m
                .to_bits(),
            baseline.envelope_diagnostics().boundaries[wall_idx]
                .foundation_depth_m
                .to_bits(),
            "the unrelated slab must not join the wall's periodic ground group"
        );
    }
    assert_eq!(
        edited_wall.area_m2.to_bits(),
        baseline_wall.area_m2.to_bits(),
        "the unrelated slab must not change the wall's exposed area"
    );
    drop(dir);
}

/// A conditioned-finished 849 ft^2 variant of the mixed fixture's basement
/// slab, buried 7 ft, retains the realistic ISO 13370 conductance rather
/// than the legacy perimeter method's roughly 99 W/K.
#[test]
fn deep_basement_slab_has_realistic_ground_conductance() {
    let original = std::fs::read_to_string(
        project_root()
            .join("tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"),
    )
    .expect("the mixed-foundation fixture reads");
    let edited = original
        .replacen("<Area>950.0</Area>", "<Area>849.0</Area>", 1)
        .replacen("<CarpetFraction>0.0</CarpetFraction>", "", 1)
        .replacen("<CarpetRValue>0.0</CarpetRValue>", "", 1);
    assert_ne!(
        edited, original,
        "the basement slab takes the required area"
    );
    let (dir, path) = temp_file::temp_file("deep-basement-849.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");

    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path.clone());
    let dwelling = Dwelling::from_config(config).expect("the mixed-foundation dwelling builds");
    let building = hares_input::parse_hpxml(&path).expect("the mixed-foundation HPXML parses");
    let slab_idx = building
        .boundaries
        .iter()
        .position(|boundary| boundary.id == "Slab1")
        .expect("the fixture has Slab1");
    let slab = &building.boundaries[slab_idx];
    let spec = slab.slab_spec.as_ref().expect("Slab1 has a thermal spec");
    assert!((slab.area_m2 - 849.0 * 0.092_903_04).abs() < 1e-9);
    assert!((spec.burial_depth_m - 7.0 * 0.3048).abs() < 1e-9);
    assert_eq!(spec.carpet_fraction, 0.8);
    assert_eq!(spec.carpet_r_m2_k_w, 0.352_220);

    let resolved_slab = dwelling
        .resolved_model()
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "Slab1")
        .expect("resolved model exposes Slab1");
    let resolved_ua = resolved_slab.area_m2 / resolved_slab.r_effective_m2k_w;
    assert!(
        (30.0..=34.0).contains(&resolved_ua),
        "the deep basement slab's conductance must be 30-34 W/K, got {resolved_ua}"
    );
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    {
        let ua = dwelling.envelope_diagnostics().boundaries[slab_idx].ua_w_per_k;
        assert!(
            (30.0..=34.0).contains(&ua),
            "the deep basement slab's conductance must be 30-34 W/K, got {ua}"
        );
    }
    drop(dir);
}

/// Non-default site soil properties follow the real HPXML-to-dwelling path:
/// conductivity and diffusivity both reach the slab kernel, and diffusivity
/// also reaches the thermal solver's ground-temperature configuration.
#[test]
fn site_soil_reaches_the_slab_kernel_and_solver_config() {
    use hares_physics::ground::{
        DEFAULT_SOIL_CONDUCTIVITY_W_M_K, SlabGroundInput, iso13370_slab_ground,
    };

    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let edited = original.replace(
        "<SiteType>suburban</SiteType>",
        "<SiteType>suburban</SiteType>\
         <Soil><Conductivity>1.1</Conductivity>\
         <extension><Diffusivity>0.02288</Diffusivity></extension></Soil>",
    );
    assert_ne!(edited, original, "the fixture gains explicit site soil");
    let (dir, path) = temp_file::temp_file("base-site-soil.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");

    let building = hares_input::parse_hpxml(&path).expect("the edited HPXML parses");
    assert_ne!(
        building.soil_conductivity_w_m_k, DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        "the fixture must exercise non-default conductivity"
    );
    let slab_idx = building
        .boundaries
        .iter()
        .position(|boundary| boundary.id == "Slab1")
        .expect("the fixture has Slab1");
    let slab = &building.boundaries[slab_idx];
    let spec = slab.slab_spec.as_ref().expect("Slab1 has a thermal spec");
    assert_eq!(spec.perimeter_insulation_r_m2_k_w, 0.0);
    assert_eq!(spec.under_slab_insulation_r_m2_k_w, 0.0);
    assert_eq!(spec.exterior_horizontal_insulation_r_m2_k_w, 0.0);
    let expected = iso13370_slab_ground(&SlabGroundInput {
        area_m2: slab.area_m2,
        exposed_perimeter_m: spec.exposed_perimeter_m,
        burial_depth_m: spec.burial_depth_m,
        soil_conductivity_w_m_k: building.soil_conductivity_w_m_k,
        soil_diffusivity_m2_per_day: building.soil_diffusivity_m2_per_day,
        wall_thickness_m: spec.wall_thickness_m,
        slab_thickness_m: spec.thickness_m,
        carpet_fraction: spec.carpet_fraction,
        carpet_r_m2_k_w: spec.carpet_r_m2_k_w,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    })
    .expect("the site-soil slab input is valid");

    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path);
    let dwelling = Dwelling::from_config(config).expect("the site-soil dwelling builds");
    let resolved_slab = dwelling
        .resolved_model()
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "Slab1")
        .expect("resolved model exposes Slab1");
    assert_eq!(
        resolved_slab.r_effective_m2k_w.to_bits(),
        expected.r_total_m2_k_w.to_bits(),
        "the assembled slab uses the HPXML site conductivity"
    );
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    {
        let diagnostic = &dwelling.envelope_diagnostics().boundaries[slab_idx];
        assert_eq!(
            diagnostic.r_total_m2_k_w.to_bits(),
            expected.r_total_m2_k_w.to_bits(),
            "the assembled slab uses the HPXML site conductivity"
        );
        assert_eq!(
            diagnostic.foundation_depth_m.to_bits(),
            expected.effective_ground_depth_m.to_bits(),
            "the assembled slab uses the HPXML site diffusivity for its equivalent depth"
        );
    }
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .soil_diffusivity_m2_per_day
            .to_bits(),
        building.soil_diffusivity_m2_per_day.to_bits(),
        "the live thermal solver receives the HPXML site diffusivity"
    );
    drop(dir);
}

/// base.xml's slab read-back under the ISO 13370 model: the
/// `R_fictitious + R_floor + R_si` zone-to-ground total and the concrete
/// mass capacitance.
const SLAB_ISO_R_BITS: u64 = 2.3114750675092437_f64.to_bits();
const SLAB_ISO_C_BITS: u64 = 26912331.0010368_f64.to_bits();
