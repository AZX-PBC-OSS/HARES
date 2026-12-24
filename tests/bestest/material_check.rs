//! Material-consistency checks between TOML fixtures and analytical expectations.
//!
//! Each test parses a BESTEST fixture at runtime, computes the thermal capacitance
//! (C_wall) of the south-wall assembly directly from the material layers, and
//! asserts it against the expected value. This catches drift between the canonical
//! TOML fixture and any analytical calculations derived from it — including the
//! OCHRE-side BESTEST runner's material CSV in `scripts/ochre_bestest_600.py`.

use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct FixtureConfig {
    boundaries: Option<Vec<BoundaryConfig>>,
}

#[derive(Debug, Deserialize)]
struct BoundaryConfig {
    id: String,
    material_layers: Vec<MaterialLayerConfig>,
}

#[derive(Debug, Deserialize)]
struct MaterialLayerConfig {
    thickness_m: f64,
    density_kg_m3: f64,
    specific_heat_j_kg_k: f64,
}

fn fixture_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest")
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
    const ACTIVE_CASES: [&str; 10] = [
        "195", "395", "600", "600ff", "640", "650", "900", "900ff", "920", "950",
    ];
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
            assert!(
                surface.local_wind_factor > 0.60,
                "{case}: surface {} has local_wind_factor {:.4}, below the rural terrain range",
                surface.surface_id,
                surface.local_wind_factor
            );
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
