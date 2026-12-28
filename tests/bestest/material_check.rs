//! Material-consistency checks between TOML fixtures and analytical expectations.
//!
//! These tests parse BESTEST fixtures and assemble their networks, then check
//! wall, floor, and roof resistance, capacitance, area, and RC subdivision
//! against analytical expectations. The Case 600 wall witness also anchors the
//! OCHRE-side runner's material CSV in `scripts/ochre_bestest_600.py`.

use serde::Deserialize;
use std::path::Path;

use super::cases::ACTIVE_CASES;

#[derive(Debug, Deserialize)]
struct FixtureConfig {
    boundaries: Option<Vec<BoundaryConfig>>,
    windows: Option<Vec<WindowConfig>>,
}

#[derive(Debug, Deserialize)]
struct BoundaryConfig {
    id: String,
    solar_absorptance: Option<f64>,
    emittance: Option<f64>,
    exterior_solar_absorptance: Option<f64>,
    exterior_emittance: Option<f64>,
    exterior_roughness: Option<String>,
    exterior_wind_factor: Option<f64>,
    material_layers: Vec<MaterialLayerConfig>,
}

#[derive(Debug, Deserialize)]
struct WindowConfig {
    u_factor_w_m2_k: f64,
    shgc: f64,
}

#[derive(Debug, Deserialize)]
struct MaterialLayerConfig {
    thickness_m: f64,
    conductivity_w_m_k: f64,
    density_kg_m3: f64,
    specific_heat_j_kg_k: f64,
}

const LIGHTWEIGHT_CASES: [&str; 6] = ["195", "395", "600", "600ff", "640", "650"];

fn fixture_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest")
}

fn load_fixture_boundaries(case: &str) -> Vec<BoundaryConfig> {
    let path = fixture_root().join(format!("{case}.toml"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", path.display()));
    let config: FixtureConfig =
        toml::from_str(&text).unwrap_or_else(|err| panic!("failed to parse {case}.toml: {err}"));
    config
        .boundaries
        .expect("fixture must declare [[boundaries]]")
}

fn assert_rel_close(actual: f64, expected: f64, rel_tol: f64, context: &str) {
    let rel_err = (actual - expected).abs() / expected.abs().max(1e-12);
    assert!(
        rel_err <= rel_tol,
        "{context}: actual {actual:.9} deviates from expected {expected:.9} by {:.3}% (tolerance {:.3}%)",
        rel_err * 100.0,
        rel_tol * 100.0
    );
}

/// BESTEST Case 600 south-wall thermal capacitance derived from the
/// three material layers defined in `tests/fixtures/bestest/600.toml`:
///
/// | Layer          | thickness [m] | density [kg/m³] | c_p [J/(kg·K)] | contribution [J/(m²·K)] |
/// |----------------|---------------|-----------------|-----------------|--------------------------|
/// | Wood siding    | 0.009         | 530             | 900             | 4293                     |
/// | Insulation     | 0.066         | 12              | 840             | 665.28                   |
/// | Plasterboard   | 0.012         | 950             | 840             | 9576                     |
/// | **C_wall**     |               |                 |                 | **14 534**               |
///
/// C_wall = Σ thickness × density × specific_heat.
const EXPECTED_C_WALL_J_PER_M2K: f64 = 14_534.0;

/// Tolerance expressed as a fraction of the expected value.  0.1% ensures the
/// computed value is within 14 520–14 549 J/(m²·K).
const C_WALL_TOLERANCE: f64 = 0.001;

/// Parse `tests/fixtures/bestest/600.toml`, extract the south-wall material
/// layers, sum their thermal capacitance contributions, and assert the result
/// matches the expected value within 0.1%.
///
/// This test catches drift between the canonical HARES fixture and any
/// analytical calculation derived from it — including the OCHRE-side BESTEST
/// runner's material CSV.
#[test]
fn south_wall_c_wall_matches_fixture() {
    let fixture_path = fixture_root().join("600.toml");
    let toml_str = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", fixture_path.display()));

    let config: FixtureConfig =
        toml::from_str(&toml_str).unwrap_or_else(|e| panic!("failed to parse TOML fixture: {e}"));

    let boundaries = config
        .boundaries
        .as_ref()
        .expect("600.toml must have [[boundaries]]");

    let south_wall = boundaries
        .iter()
        .find(|b| b.id == "south-wall")
        .expect("600.toml must contain a south-wall boundary");

    let c_wall: f64 = south_wall
        .material_layers
        .iter()
        .map(|l| l.thickness_m * l.density_kg_m3 * l.specific_heat_j_kg_k)
        .sum();

    let abs_delta = (c_wall - EXPECTED_C_WALL_J_PER_M2K).abs();
    let rel_delta = abs_delta / EXPECTED_C_WALL_J_PER_M2K;
    let pct = rel_delta * 100.0;
    let tol_pct = C_WALL_TOLERANCE * 100.0;

    assert!(
        rel_delta <= C_WALL_TOLERANCE,
        "south-wall C_wall = {c_wall:.2} J/(m²·K) deviates from expected \
         {EXPECTED_C_WALL_J_PER_M2K:.2} J/(m²·K) by {pct:.4}% \
         (tolerance {tol_pct:.4}%)",
    );
}

/// The ten active BESTEST fixtures assemble their gross south wall (21.6 m²
/// minus the attached 12.0 m² of south windows on the glazed cases, leaving
/// 9.6 m² net opaque wall on Case 600 and the 21.6 m² opaque wall on the
/// windowless/in-depth cases) and declare ASHRAE 140's flat-open rural
/// terrain, so every assembled exterior surface carries a rural wind factor.
#[test]
fn active_fixtures_assemble_with_gross_south_wall_and_rural_terrain() {
    for case in ACTIVE_CASES {
        let path = fixture_root().join(format!("{case}.toml"));
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case}: {err}"));
        let resolved = dwelling.resolved_model();
        let south_wall = resolved
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "south-wall")
            .unwrap_or_else(|| panic!("{case}: assembled network has no south-wall"));
        let expected_net_area_m2 = if matches!(case, "195" | "395" | "920") {
            21.6
        } else {
            9.6
        };
        assert!(
            (south_wall.area_m2 - expected_net_area_m2).abs() < 1e-9,
            "{case}: south-wall net area {:.3} m², expected {expected_net_area_m2} m²",
            south_wall.area_m2
        );

        let surfaces = &dwelling.thermal_solver().config().exterior_surfaces;
        assert!(
            !surfaces.is_empty(),
            "{case}: the assembled solver carries no exterior surfaces"
        );
        for surface in surfaces {
            if surface.tilt_deg == 180.0 {
                assert_eq!(
                    surface.local_wind_factor, 0.0,
                    "{case}: raised-floor underside surface {} must be wind-sheltered",
                    surface.surface_id
                );
            } else {
                assert!(
                    surface.local_wind_factor > 0.60,
                    "{case}: surface {} has local_wind_factor {:.4}, below the rural terrain range",
                    surface.surface_id,
                    surface.local_wind_factor
                );
            }
        }
    }
}

/// Reparse 600.toml and independently verify that the north, east, and west
/// walls share identical material-layer properties with the south wall.
/// This confirms that all four wall boundaries in the fixture describe the
/// same construction assembly.
#[test]
fn all_walls_share_identical_material_layers() {
    let fixture_path = fixture_root().join("600.toml");
    let toml_str = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", fixture_path.display()));

    let config: FixtureConfig = toml::from_str(&toml_str).unwrap();
    let boundaries = config.boundaries.as_ref().unwrap();

    let wall_ids = ["south-wall", "north-wall", "east-wall", "west-wall"];

    let mut reference_c_wall: Option<f64> = None;

    for &wall_id in &wall_ids {
        let boundary = boundaries
            .iter()
            .find(|b| b.id == wall_id)
            .unwrap_or_else(|| panic!("600.toml must contain a {wall_id} boundary"));

        let c_wall: f64 = boundary
            .material_layers
            .iter()
            .map(|l| l.thickness_m * l.density_kg_m3 * l.specific_heat_j_kg_k)
            .sum();

        match reference_c_wall {
            None => reference_c_wall = Some(c_wall),
            Some(expected) => {
                assert!(
                    (c_wall - expected).abs() < 0.01,
                    "{wall_id} C_wall = {c_wall:.2} J/(m²·K) differs from \
                     reference {expected:.2} J/(m²·K)",
                );
            }
        }
    }
}

/// Glazed walls must assemble their RC thermal capacitance from the net opaque
/// area after subtracting attached window areas, not from the gross declared
/// wall area. On Case 900FF, the south wall has 21.6 m2 gross area minus
/// 12.0 m2 of south windows (9.6 m2 net), so its assembled concrete wall
/// capacitance must be 9.6 / 21.6 of the unglazed 21.6 m2 north wall.
#[test]
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
fn glazed_walls_assemble_rc_capacitance_at_net_opaque_area() {
    for (case_file, wall_idx, expected_net_area_m2, areal_cap_j_m2_k) in [
        // Case 900FF south wall: 0.009*530*900 + 0.0615*10*1400 + 0.100*1400*1000 = 145154 J/(m2*K)
        ("900ff.toml", 0usize, 9.6_f64, 145_154.0_f64),
        // Case 600 south wall: 0.009*530*900 + 0.066*12*840 + 0.012*950*840 = 14534.28 J/(m2*K)
        ("600.toml", 0usize, 9.6_f64, 14_534.28_f64),
        // Case 920 east wall: 16.2 m2 gross minus 6.0 m2 east window = 10.2 m2 net
        ("920.toml", 2usize, 10.2_f64, 145_154.0_f64),
    ] {
        let path = fixture_root().join(case_file);
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case_file}: {err}"));
        let diag = &dwelling.envelope_diagnostics().boundaries[wall_idx];
        assert!(
            (diag.area_m2 - expected_net_area_m2).abs() < 1e-9,
            "{case_file}: expected net wall area {expected_net_area_m2} m2, got {:.4} m2",
            diag.area_m2
        );
        let expected_cap_j_k = expected_net_area_m2 * areal_cap_j_m2_k;
        let rel_err = (diag.capacitance_j_k - expected_cap_j_k).abs() / expected_cap_j_k;
        assert!(
            rel_err < 1e-3,
            "{case_file}: glazed wall RC capacitance {:.1} J/K does not match net area \
             ({expected_net_area_m2} m2 * {areal_cap_j_m2_k:.2} J/(m2*K) = {expected_cap_j_k:.1} J/K, \
             relative error {:.2}%)",
            diag.capacitance_j_k,
            rel_err * 100.0
        );
    }
}

/// The six lightweight cases carry the corrected 25 mm timber floor layer
/// (ASHRAE 140 Table 5-2 / 7-1 and NREL BESTEST-GSR: 650 kg/m3, 1200 J/(kg K)):
/// 19,500 J/(m2 K) areal capacitance, unchanged 0.178571 m2 K/W resistance,
/// and 936,000 J/K assembled at the 48 m2 floor area. The 1.003 m underfloor
/// insulation declares the Table 5-2 footnote b minimum 0/0 density and
/// specific heat, so the whole floor stack carries the timber-only
/// 936,000 J/K.
#[test]
fn lightweight_floor_timber_matches_standard_capacitance_and_resistance() {
    const TIMBER_R_M2K_W: f64 = 0.025 / 0.140;
    const TIMBER_AREAL_CAPACITY_J_M2K: f64 = 19_500.0;
    const FLOOR_AREA_M2: f64 = 48.0;
    const ASSEMBLED_TIMBER_CAPACITY_J_K: f64 = TIMBER_AREAL_CAPACITY_J_M2K * FLOOR_AREA_M2;
    const FULL_STACK_CAPACITY_J_K: f64 = FLOOR_AREA_M2 * 19_500.0;

    for case in LIGHTWEIGHT_CASES {
        let boundaries = load_fixture_boundaries(case);
        let floor = boundaries
            .iter()
            .find(|b| b.id == "floor")
            .unwrap_or_else(|| panic!("{case}: fixture has no floor boundary"));
        let insulation = floor
            .material_layers
            .first()
            .unwrap_or_else(|| panic!("{case}: floor declares no material layers"));
        assert_eq!(
            insulation.density_kg_m3, 0.0,
            "{case}: underfloor insulation declares the Table 5-2 footnote b minimum 0 kg/m3"
        );
        assert_eq!(
            insulation.specific_heat_j_kg_k, 0.0,
            "{case}: underfloor insulation declares the Table 5-2 footnote b minimum 0 J/(kg K)"
        );
        let timber = floor
            .material_layers
            .last()
            .unwrap_or_else(|| panic!("{case}: floor declares no material layers"));
        assert_eq!(timber.thickness_m, 0.025, "{case}: timber thickness");
        assert_eq!(
            timber.conductivity_w_m_k, 0.140,
            "{case}: timber conductivity"
        );
        assert_eq!(timber.density_kg_m3, 650.0, "{case}: timber density");
        assert_eq!(
            timber.specific_heat_j_kg_k, 1200.0,
            "{case}: timber specific heat"
        );
        assert_rel_close(
            timber.thickness_m / timber.conductivity_w_m_k,
            TIMBER_R_M2K_W,
            1e-9,
            &format!("{case}: timber resistance"),
        );
        assert_rel_close(
            timber.thickness_m * timber.density_kg_m3 * timber.specific_heat_j_kg_k,
            TIMBER_AREAL_CAPACITY_J_M2K,
            1e-9,
            &format!("{case}: timber areal capacitance"),
        );

        let path = fixture_root().join(format!("{case}.toml"));
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case}: {err}"));
        let resolved = dwelling.resolved_model();
        let floor_boundary = resolved
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "floor")
            .unwrap_or_else(|| panic!("{case}: assembled network has no floor boundary"));
        assert_eq!(floor_boundary.area_m2, FLOOR_AREA_M2, "{case}: floor area");
        assert_eq!(
            floor_boundary.layers.len(),
            floor.material_layers.len(),
            "{case}: resolved floor layer count"
        );
        let resolved_timber = floor_boundary
            .layers
            .last()
            .unwrap_or_else(|| panic!("{case}: resolved floor has no layers"));
        assert_rel_close(
            resolved_timber.r_m2k_w,
            TIMBER_R_M2K_W,
            1e-9,
            &format!("{case}: resolved timber resistance"),
        );
        assert_rel_close(
            resolved_timber.c_j_m2k,
            TIMBER_AREAL_CAPACITY_J_M2K,
            1e-9,
            &format!("{case}: resolved timber areal capacitance"),
        );
        assert_rel_close(
            resolved_timber.c_j_m2k * floor_boundary.area_m2,
            ASSEMBLED_TIMBER_CAPACITY_J_K,
            1e-9,
            &format!("{case}: assembled timber capacitance"),
        );
        assert_rel_close(
            floor_boundary.c_j_k,
            FULL_STACK_CAPACITY_J_K,
            1e-9,
            &format!("{case}: assembled floor full-stack capacitance"),
        );
    }
}

/// Every active fixture declares and assembles the ASHRAE 140 Table 5-2
/// footnote b minimum `0/0` density and specific heat on its underfloor
/// insulation layer, lightweight and heavyweight alike.
#[test]
fn active_fixtures_assemble_massless_underfloor_insulation() {
    for case in ACTIVE_CASES {
        let boundaries = load_fixture_boundaries(case);
        let floor = boundaries
            .iter()
            .find(|b| b.id == "floor")
            .unwrap_or_else(|| panic!("{case}: fixture has no floor boundary"));
        let insulation = floor
            .material_layers
            .first()
            .unwrap_or_else(|| panic!("{case}: floor declares no material layers"));
        assert!(
            matches!(insulation.thickness_m, 1.003 | 1.007),
            "{case}: underfloor insulation thickness {} m",
            insulation.thickness_m
        );
        assert_eq!(
            insulation.conductivity_w_m_k, 0.040,
            "{case}: underfloor insulation conductivity"
        );
        assert_eq!(
            insulation.density_kg_m3, 0.0,
            "{case}: underfloor insulation density is the Table 5-2 footnote b minimum 0"
        );
        assert_eq!(
            insulation.specific_heat_j_kg_k, 0.0,
            "{case}: underfloor insulation specific heat is the Table 5-2 footnote b minimum 0"
        );

        let path = fixture_root().join(format!("{case}.toml"));
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case}: {err}"));
        let resolved_floor = dwelling
            .resolved_model()
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "floor")
            .unwrap_or_else(|| panic!("{case}: assembled network has no floor boundary"));
        let resolved_insulation = resolved_floor
            .layers
            .first()
            .unwrap_or_else(|| panic!("{case}: resolved floor has no insulation layer"));
        assert_eq!(
            resolved_insulation.c_j_m2k, 0.0,
            "{case}: the assembled underfloor insulation has zero capacitance"
        );
        assert_rel_close(
            resolved_insulation.r_m2k_w,
            insulation.thickness_m / insulation.conductivity_w_m_k,
            1e-9,
            &format!("{case}: assembled underfloor insulation resistance"),
        );
    }
}

/// ASHRAE 140's opaque radiative properties. The Case 600 family (Table
/// 5-2 and 140-2023 Section 7's fabric tables) declares solar absorptance
/// 0.6 and IR emittance 0.9 on every opaque boundary. The in-depth pair
/// declares exterior solar absorptance 0.1 on the above-grade walls and
/// roof (ASHRAE 140-2017 Table B1-3), with the pair's IR emittance: 0.1 on
/// every face of Case 195 (5.2.3.2.1/5.2.3.4.1) and 0.9 on every face of
/// Case 395. The floor's stored `solar_absorptance`/`emittance` pair is its
/// interior-face optics (interior floor absorptance 0.6, emittance per case);
/// its exterior face carries the separate raised-floor override with zero
/// underside solar absorptance and the standard's emittance.
fn expected_boundary_optics(case: &str, boundary: &BoundaryConfig) -> (f64, f64) {
    let is_floor = boundary.id == "floor";
    match (case, is_floor) {
        ("195", true) => (0.6, 0.1),
        ("195", false) => (0.1, 0.1),
        ("395", false) => (0.1, 0.9),
        _ => (0.6, 0.9),
    }
}

/// Every active fixture declares the standard's boundary optics explicitly
/// (no silent 0.70/0.90 fallbacks) and the transparent fixtures keep the
/// calculated clear double-pane glazing values: U 3.0 W/(m2 K) and the
/// fixture's rounded SHGC 0.769 (Table 5-11 prints 0.76989). A dropped floor optic falls back
/// to the EnergyPlus defaults (absorptance 0.70, emittance 0.90) and
/// distorts the interior shortwave split and the star-mesh radiation
/// without any assembly error.
#[test]
fn active_fixtures_declare_standard_boundary_optics_and_glazing() {
    for case in ACTIVE_CASES {
        let path = fixture_root().join(format!("{case}.toml"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read fixture {case}: {err}"));
        let config: FixtureConfig = toml::from_str(&text)
            .unwrap_or_else(|err| panic!("failed to parse {case}.toml: {err}"));
        let boundaries = config
            .boundaries
            .expect("fixture must declare [[boundaries]]");
        for boundary in &boundaries {
            let (absorptance, emittance) = expected_boundary_optics(case, boundary);
            assert_eq!(
                boundary.solar_absorptance,
                Some(absorptance),
                "{case}: boundary {} carries solar_absorptance {:?}, not the standard's {absorptance}",
                boundary.id,
                boundary.solar_absorptance
            );
            assert_eq!(
                boundary.emittance,
                Some(emittance),
                "{case}: boundary {} carries emittance {:?}, not the standard's {emittance}",
                boundary.id,
                boundary.emittance
            );
            if boundary.id == "floor" {
                assert_eq!(
                    boundary.exterior_solar_absorptance,
                    Some(0.0),
                    "{case}: the raised-floor underside absorbs no solar"
                );
                assert_eq!(
                    boundary.exterior_emittance,
                    Some(emittance),
                    "{case}: the raised-floor exterior emittance is the standard's {emittance}"
                );
                assert_eq!(
                    boundary.exterior_wind_factor,
                    Some(0.0),
                    "{case}: the raised-floor underside is wind-sheltered"
                );
            }
            if matches!(
                boundary.id.as_str(),
                "south-wall" | "north-wall" | "east-wall" | "west-wall" | "roof" | "floor"
            ) {
                assert_eq!(
                    boundary.exterior_roughness.as_deref(),
                    Some("Rough"),
                    "{case}: ASHRAE 140 Table 5-6 declares {} Rough",
                    boundary.id
                );
            }
        }

        // The windowless in-depth controls declare no windows at all; the
        // eight transparent fixtures pin the calculated clear double-pane
        // pair (ASHRAE 140 Table 5-11) on every window.
        if matches!(case, "195" | "395") {
            assert!(
                config.windows.is_none_or(|windows| windows.is_empty()),
                "{case}: the windowless in-depth control declares no [[windows]]"
            );
            continue;
        }
        let windows = config
            .windows
            .unwrap_or_else(|| panic!("{case}: the transparent fixture must declare [[windows]]"));
        assert!(
            !windows.is_empty(),
            "{case}: the transparent fixture declares at least one window"
        );
        for window in &windows {
            assert_eq!(
                window.u_factor_w_m2_k, 3.0,
                "{case}: ASHRAE 140 Table 5-11's calculated double-pane U-factor is 3.0"
            );
            assert_eq!(
                window.shgc, 0.769,
                "{case}: the fixture's rounded Table 5-11 double-pane SHGC is 0.769"
            );
        }
    }
}

/// The corrected timber capacitance pushes the 25 mm layer across the diurnal
/// RC split threshold: its 0.178571 m2 K/W and 19,500 J/(m2 K) resolve into
/// two sub-layers instead of one. The 1.003 m underfloor insulation declares
/// the Table 5-2 footnote b 0/0 minimum, whose zero-capacitance node the
/// assembly conservatively floors at `MIN_CAPACITANCE_J_K = 1,000 J/K`; the
/// lightweight floor therefore carries three RC nodes: the timber's two
/// diurnal sub-layers plus the floored insulation node.
#[test]
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
fn lightweight_floor_carries_the_timber_sublayers_and_floored_insulation_node() {
    const EXPECTED_FLOOR_RC_NODES: usize = 3;
    const FULL_STACK_CAPACITY_J_K: f64 = 48.0 * 19_500.0;

    for case in LIGHTWEIGHT_CASES {
        let path = fixture_root().join(format!("{case}.toml"));
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case}: {err}"));
        let resolved = dwelling.resolved_model();
        let floor_idx = resolved
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "floor")
            .unwrap_or_else(|| panic!("{case}: assembled network has no floor boundary"));
        let diagnostics = dwelling.envelope_diagnostics();
        let floor_diag = diagnostics
            .boundaries
            .iter()
            .find(|diag| diag.boundary_idx == floor_idx)
            .unwrap_or_else(|| panic!("{case}: no diagnostic for floor boundary {floor_idx}"));
        assert_eq!(
            floor_diag.n_rc_nodes, EXPECTED_FLOOR_RC_NODES,
            "{case}: floor RC node count"
        );
        assert_rel_close(
            floor_diag.capacitance_j_k,
            FULL_STACK_CAPACITY_J_K,
            1e-9,
            &format!("{case}: floor diagnostic capacitance"),
        );
    }
}

/// All ten active fixtures share the standard roof stack (0.019 m wood,
/// 0.1118 m insulation, 0.010 m board): R = 2.993214 m2 K/W, areal
/// capacitance 18,169.944 J/(m2 K), and 872,157.312 J/K assembled at 48 m2.
#[test]
fn active_fixtures_assemble_the_standard_roof_resistance_and_capacitance() {
    const ROOF_R_M2K_W: f64 = 0.019 / 0.140 + 0.1118 / 0.040 + 0.010 / 0.160;
    const ROOF_AREAL_CAPACITY_J_M2K: f64 = 18_169.944;
    const ROOF_AREA_M2: f64 = 48.0;
    const ROOF_CAPACITY_J_K: f64 = ROOF_AREAL_CAPACITY_J_M2K * ROOF_AREA_M2;

    for case in ACTIVE_CASES {
        let boundaries = load_fixture_boundaries(case);
        let roof = boundaries
            .iter()
            .find(|b| b.id == "roof")
            .unwrap_or_else(|| panic!("{case}: fixture has no roof boundary"));
        let fixture_r: f64 = roof
            .material_layers
            .iter()
            .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
            .sum();
        let fixture_c: f64 = roof
            .material_layers
            .iter()
            .map(|layer| layer.thickness_m * layer.density_kg_m3 * layer.specific_heat_j_kg_k)
            .sum();
        assert_rel_close(fixture_r, ROOF_R_M2K_W, 1e-9, &format!("{case}: roof R"));
        assert_rel_close(
            fixture_c,
            ROOF_AREAL_CAPACITY_J_M2K,
            1e-9,
            &format!("{case}: roof areal capacitance"),
        );

        let path = fixture_root().join(format!("{case}.toml"));
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("failed to assemble {case}: {err}"));
        let resolved = dwelling.resolved_model();
        let roof_boundary = resolved
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "roof")
            .unwrap_or_else(|| panic!("{case}: assembled network has no roof boundary"));
        assert_eq!(roof_boundary.area_m2, ROOF_AREA_M2, "{case}: roof area");
        let resolved_r: f64 = roof_boundary.layers.iter().map(|l| l.r_m2k_w).sum();
        let resolved_c: f64 = roof_boundary.layers.iter().map(|l| l.c_j_m2k).sum();
        assert_rel_close(
            resolved_r,
            ROOF_R_M2K_W,
            1e-9,
            &format!("{case}: resolved roof R"),
        );
        assert_rel_close(
            resolved_c,
            ROOF_AREAL_CAPACITY_J_M2K,
            1e-9,
            &format!("{case}: resolved roof areal capacitance"),
        );
        assert_rel_close(
            roof_boundary.c_j_k,
            ROOF_CAPACITY_J_K,
            1e-9,
            &format!("{case}: assembled roof capacitance"),
        );
    }
}

/// Every active fixture's production solver builder wires the exact-T^4
/// StarMesh longwave enclosure and the dynamic ISO 15099 window-convection
/// surfaces from the same floating-node Schur maps and unified 0.84 glass
/// emissivity. Windowless in-depth controls wire no window surfaces, and
/// windows never enter the opaque TARP convection list.
#[test]
fn star_mesh_wires_exact_longwave_and_unified_window_interior_convection() {
    for case in ACTIVE_CASES {
        let path = fixture_root().join(format!("{case}.toml"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read fixture {case}: {err}"));
        let fixture: FixtureConfig = toml::from_str(&text)
            .unwrap_or_else(|err| panic!("failed to parse {case}.toml: {err}"));
        let fixture_windows = fixture.windows.map(|windows| windows.len()).unwrap_or(0);
        let dwelling = hares_core::Dwelling::from_toml_config(&path)
            .unwrap_or_else(|err| panic!("{case}: assembles: {err}"));
        let cfg = dwelling.thermal_solver().config();
        let exchange = &cfg.interior_exchange;

        assert!(
            exchange.is_active(),
            "{case}: the StarMesh conditioned enclosure must configure interior exchange surfaces"
        );
        let covered: usize = exchange
            .radiation_enclosures
            .iter()
            .map(|enclosure| enclosure.surface_len)
            .sum();
        assert_eq!(
            covered,
            exchange.radiation_surfaces.len(),
            "{case}: enclosures must partition the radiation surface list"
        );
        assert!(
            cfg.interior_lwr_zones.is_empty(),
            "{case}: StarMesh mode must not also register the legacy ScriptF zone path"
        );
        assert_eq!(
            exchange.window_surfaces.len(),
            fixture_windows,
            "{case}: every conditioned exterior window must register a window exchange surface"
        );
        let mut window_cols = std::collections::HashSet::new();
        for window in &exchange.window_surfaces {
            let radiation = &exchange.radiation_surfaces[window.radiation_surface_index];
            assert_eq!(
                radiation.input_col, window.surface_input_col,
                "{case}: the window entry must name the same glass-node input column as its \
                 radiation surface"
            );
            assert_eq!(
                radiation.emissivity,
                hares_envelope::EMISSIVITY_WINDOW,
                "{case}: the window radiation surface must keep the unified 0.84 emissivity"
            );
            assert_eq!(window.zone_id, cfg.indoor_zone_id);
            assert_eq!(window.tilt_deg, 90.0, "{case}: vertical window tilt");
            assert_eq!(
                window.height_m,
                hares_envelope::NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M,
                "{case}: a fixture without an explicit window height takes the general default"
            );
            assert!(
                window.h_static_w_m2_k > 0.0,
                "{case}: the window static convection film must be positive"
            );
            assert!(
                window_cols.insert(window.surface_input_col),
                "{case}: each window glass node carries its own input column"
            );
            assert!(
                cfg.interior_convection_surfaces
                    .iter()
                    .all(|surface| surface.surface_input_col != window.surface_input_col),
                "{case}: glazing must not register in the opaque TARP convection list"
            );
        }
        for surface in &cfg.interior_convection_surfaces {
            for &window_col in &window_cols {
                assert!(
                    surface
                        .cross_surface_inputs
                        .iter()
                        .any(|(col, _)| *col == window_col),
                    "{case}: opaque TARP surface {} must see window glass-node column \
                     {window_col} in its backward-Euler reconstruction",
                    surface.surface_input_col
                );
            }
        }
    }
}

/// A configured window height replaces the general 1.2192 m default in the
/// ISO 15099 metadata, while an undeclared sibling window keeps the default.
#[test]
fn configured_window_height_reaches_the_window_exchange_metadata() {
    let source =
        std::fs::read_to_string(fixture_root().join("600.toml")).expect("read Case 600 fixture");
    let epw = fixture_root()
        .join("../../../data/examples/USA_CO_Denver.epw")
        .canonicalize()
        .expect("canonicalize Denver EPW");
    let patched = source
        .replacen(
            "[[windows]]\nid = \"south-window-1\"\n",
            "[[windows]]\nid = \"south-window-1\"\nheight_m = 2.0\n",
            1,
        )
        .replace(
            "epw_path = \"../../../data/examples/USA_CO_Denver.epw\"",
            &format!("epw_path = \"{}\"", epw.display()),
        );
    assert_ne!(
        patched, source,
        "the fixture text must carry the window block and EPW path"
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("600-window-height.toml");
    std::fs::write(&path, patched).expect("write patched fixture");
    let dwelling = hares_core::Dwelling::from_toml_config(&path)
        .unwrap_or_else(|err| panic!("height fixture assembles: {err}"));
    let windows = &dwelling
        .thermal_solver()
        .config()
        .interior_exchange
        .window_surfaces;
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].height_m, 2.0);
    assert_eq!(
        windows[1].height_m,
        hares_envelope::NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M
    );
}
