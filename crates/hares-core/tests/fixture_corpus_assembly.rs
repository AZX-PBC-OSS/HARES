//! The committed fixture corpus parses through the production HPXML entry
//! point and resolves its envelope boundary inputs through the real conversion
//! path. Every committed document that the parser accepts resolves its boundary
//! inputs, so a party-surface or partition-wall change that breaks one document
//! cannot ship while the per-fixture oracles stay green.

use std::path::{Path, PathBuf};

use hares_core::dwelling::{building_to_boundary_inputs, convert_building_boundaries};
use hares_input::DefaultsStore;
use hares_input::hpxml::BoundaryType;

#[path = "../../../tests/support/lut_gap_defaults.rs"]
mod lut_gap_defaults;

/// The one committed document that deliberately omits the NFRC-rated window
/// U-factor and SHGC, declaring physical window properties instead. The
/// production parse must keep rejecting it, so the envelope conversion never
/// sees an invented resistance.
const MISSING_WINDOW_U_FACTOR_FIXTURE: &str = "base-enclosure-windows-physical-properties.xml";

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every committed HPXML fixture parses through `parse_hpxml_str` and, when
/// accepted, resolves its boundary inputs. `MISSING_WINDOW_U_FACTOR_FIXTURE`
/// is the sole expected parse rejection and must stay a rejection: its
/// windows carry no U-factor, so the parser has to fail closed rather than
/// let the conversion invent a resistance.
#[test]
fn committed_fixtures_resolve_their_envelope_boundary_inputs() {
    let root = project_root();
    let mut fixtures = Vec::new();
    collect_xml_fixtures(&root.join("tests/fixtures"), &mut fixtures);
    collect_xml_fixtures(
        &root.join("crates/hares-input/tests/fixtures"),
        &mut fixtures,
    );
    collect_xml_fixtures(&root.join("data/examples"), &mut fixtures);
    assert!(!fixtures.is_empty(), "the fixture corpus must not be empty");

    let defaults =
        DefaultsStore::load(&root.join("python/hares/defaults")).expect("the defaults tree loads");

    let mut failures = Vec::new();
    for fixture in &fixtures {
        let xml = std::fs::read_to_string(fixture).expect("fixture should be readable");
        let expected_to_fail = fixture.file_name().and_then(|name| name.to_str())
            == Some(MISSING_WINDOW_U_FACTOR_FIXTURE);
        let building = match hares_input::hpxml::parse_hpxml_str(&xml) {
            Ok(building) => {
                if expected_to_fail {
                    failures.push(format!(
                        "{}: the missing-U-factor windows must fail closed, but the parse accepted it",
                        fixture.display()
                    ));
                }
                building
            }
            Err(hares_input::hpxml::HpxmlError::DomainValidation { .. }) if expected_to_fail => {
                continue;
            }
            Err(error) => {
                failures.push(format!("{}: parse failed: {error}", fixture.display()));
                continue;
            }
        };

        if let Err(error) = building_to_boundary_inputs(
            &building,
            building.zones.len().max(1),
            &defaults,
            2.0,
            10.0,
            10.0,
        ) {
            failures.push(format!("{}: {error}", fixture.display()));
        }
    }
    assert!(
        failures.is_empty(),
        "every committed fixture must parse and resolve its envelope boundary inputs except \
         the documented fail-closed case:\n{}",
        failures.join("\n")
    );
}

/// The accepted corpus fixtures' envelope conversion under the default
/// relaxed policy raises exactly the documented LUT warnings: 3 unmatched
/// filters, all the `Garage Roof` / `Flat` miss. The 13 `tests/fixtures/parity`
/// fixtures raise none, the one fixture with physically equivalent nearest-R
/// ties (`bldg0000022`) raises none, no fenestration boundary ever carries
/// LUT provenance, and no ground-coupled foundation wall takes a LUT row
/// (the ISO 13370 path replaces the legacy `Foundation Wall` misses).
#[test]
fn committed_corpus_raises_only_the_documented_envelope_lut_warnings() {
    let root = project_root();
    let mut fixtures = Vec::new();
    collect_xml_fixtures(&root.join("tests/fixtures"), &mut fixtures);
    collect_xml_fixtures(
        &root.join("crates/hares-input/tests/fixtures"),
        &mut fixtures,
    );
    collect_xml_fixtures(&root.join("data/examples"), &mut fixtures);

    let defaults =
        DefaultsStore::load(&root.join("python/hares/defaults")).expect("the defaults tree loads");

    let mut accepted = 0usize;
    let mut unmatched_filter = 0usize;
    let mut foundation_wall = 0usize;
    let mut garage_roof = 0usize;
    let mut parity_fixtures = 0usize;
    let mut unexpected = Vec::new();

    for fixture in &fixtures {
        let xml = std::fs::read_to_string(fixture).expect("fixture should be readable");
        let Ok(building) = hares_input::hpxml::parse_hpxml_str(&xml) else {
            continue;
        };
        accepted += 1;
        if matches!(
            fixture.file_name().and_then(|name| name.to_str()),
            Some("zones_spaces_v42.xml" | "multizone_multi_head_minisplit.xml")
        ) {
            // Parser/equipment fixtures declaring no construction assemblies:
            // their ambiguous LUT selection is not part of the pinned corpus
            // warnings, and their boundary resolution is covered by
            // `committed_fixtures_resolve_their_envelope_boundary_inputs`.
            continue;
        }
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &defaults,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .unwrap_or_else(|error| panic!("{}: {error}", fixture.display()));

        for (boundary, lut) in building.boundaries.iter().zip(&conversion.lut_provenance) {
            if matches!(
                boundary.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            ) {
                assert!(
                    lut.is_none(),
                    "{}: fenestration '{}' carries LUT provenance",
                    fixture.display(),
                    boundary.id
                );
            }
        }

        let is_parity = fixture
            .components()
            .any(|part| part.as_os_str() == "parity");
        let is_equivalent_tie_fixture = fixture.to_string_lossy().contains("bldg0000022");
        for warning in &conversion.warnings {
            assert_eq!(warning.source.as_ref(), "envelope");
            if let Some(detail) = warning
                .message
                .strip_prefix("envelope_lut.unmatched_filter")
            {
                unmatched_filter += 1;
                if detail.contains("'Foundation Wall'") && detail.contains("R9") {
                    foundation_wall += 1;
                } else if detail.contains("'Garage Roof'") && detail.contains("Flat") {
                    garage_roof += 1;
                } else {
                    unexpected.push((fixture.display().to_string(), warning.message.clone()));
                }
            } else {
                unexpected.push((fixture.display().to_string(), warning.message.clone()));
            }
            assert!(
                !is_parity,
                "{}: a parity fixture must raise no envelope LUT warning: {}",
                fixture.display(),
                warning.message
            );
            assert!(
                !is_equivalent_tie_fixture,
                "{}: the equivalent nearest-R tie fixture must raise no envelope LUT warning: {}",
                fixture.display(),
                warning.message
            );
        }
        if is_parity {
            parity_fixtures += 1;
        }
    }

    assert_eq!(accepted, 67, "the accepted corpus size is pinned");
    assert_eq!(parity_fixtures, 13, "the parity fixture count is pinned");
    assert_eq!(
        unmatched_filter, 3,
        "the unmatched-filter total is pinned: {unexpected:?}"
    );
    assert_eq!(
        foundation_wall, 0,
        "no ground-coupled foundation wall takes a LUT row: {unexpected:?}"
    );
    assert_eq!(garage_roof, 3, "the Garage Roof Flat misses are pinned");
    assert!(
        unexpected.is_empty(),
        "unexpected envelope LUT warnings: {unexpected:?}"
    );
}

fn collect_xml_fixtures(dir: &Path, fixtures: &mut Vec<PathBuf>) {
    let mut entries = std::fs::read_dir(dir)
        .expect("fixture directory should be readable")
        .map(|entry| {
            entry
                .expect("fixture directory entry should be readable")
                .path()
        })
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_xml_fixtures(&path, fixtures);
        } else if path.extension().is_some_and(|extension| extension == "xml") {
            fixtures.push(path);
        }
    }
}

/// The one fixture whose flat garage roof misses the construction table
/// raises exactly one envelope warning, naming the boundary, the construction
/// name, the filter value, and the selected row.
#[test]
fn bldg0176227_raises_one_envelope_warning_for_its_flat_garage_roof() {
    let root = project_root();
    let defaults =
        DefaultsStore::load(&root.join("python/hares/defaults")).expect("the defaults tree loads");
    let xml =
        std::fs::read_to_string(root.join("tests/fixtures/resstock/2025.1/bldg0176227/home.xml"))
            .expect("the fixture reads");
    let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
    let conversion = convert_building_boundaries(
        &building,
        building.zones.len().max(1),
        &defaults,
        2.0,
        10.0,
        10.0,
        hares_input::LutFilterPolicy::RelaxAndWarn,
    )
    .expect("the fixture converts");
    assert_eq!(
        conversion.warnings.len(),
        1,
        "exactly one envelope warning: {:?}",
        conversion.warnings
    );
    let warning = &conversion.warnings[0];
    assert_eq!(warning.source.as_ref(), "envelope");
    assert!(
        warning.message.starts_with("envelope_lut.unmatched_filter"),
        "{}",
        warning.message
    );
    for needle in ["'Roof1'", "'Garage Roof'", "Flat", "selected CSV line 271"] {
        assert!(
            warning.message.contains(needle),
            "the warning must name {needle}: {}",
            warning.message
        );
    }
}

/// The closed-gap defaults overlay the fleet and regression harnesses build on
/// assembles exactly the RC the relaxed lookup selected from the real table.
/// Its appended row copies the fallback row's `Boundary Type`, so the material
/// stack it keys into is unchanged; a row copied from the wrong table line
/// silently drops a layer from those suites' physics while every mechanics
/// assertion stays green. `bldg0176227` exercises the `Garage Roof` / `Flat`
/// row.
#[test]
fn closed_gap_overlay_assembles_the_relaxed_fallbacks_own_layers() {
    let root = project_root();
    let repo_defaults = root.join("python/hares/defaults");
    let rc_bits = |inputs: &[hares_envelope::BoundaryInput]| -> Vec<Vec<(u64, u64)>> {
        inputs
            .iter()
            .map(|input| {
                input
                    .precomputed_rc
                    .iter()
                    .map(|layer| {
                        (
                            layer.resistance_m2_k_w.to_bits(),
                            layer.capacitance_kj_m2_k.to_bits(),
                        )
                    })
                    .collect()
            })
            .collect()
    };

    let real = DefaultsStore::load(&repo_defaults).expect("the defaults tree loads");
    let overlay_dir = lut_gap_defaults::closed_gap_defaults(&repo_defaults);
    let overlay = DefaultsStore::load(overlay_dir.path()).expect("the overlay defaults tree loads");

    let cases = [(
        "tests/fixtures/resstock/2025.1/bldg0176227/home.xml",
        "'Garage Roof'",
        "Flat",
    )];

    for (relative_fixture, expected_construction, expected_filter) in cases {
        let xml = std::fs::read_to_string(root.join(relative_fixture)).expect("the fixture reads");
        let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let zones = building.zones.len().max(1);

        let relaxed = convert_building_boundaries(
            &building,
            zones,
            &real,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .unwrap_or_else(|error| panic!("{relative_fixture} converts on the real table: {error}"));
        assert_eq!(
            relaxed.warnings.len(),
            1,
            "{relative_fixture}: expected one gap warning on the real table: {:?}",
            relaxed.warnings
        );
        let warning_msg = &relaxed.warnings[0].message;
        assert!(
            warning_msg.starts_with("envelope_lut.unmatched_filter")
                && warning_msg.contains(expected_construction)
                && warning_msg.contains(expected_filter),
            "{relative_fixture}: expected unmatched filter for {expected_construction} / {expected_filter}, got {warning_msg}"
        );

        let closed = convert_building_boundaries(
            &building,
            zones,
            &overlay,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::FailClosed,
        )
        .unwrap_or_else(|error| {
            panic!("{relative_fixture}: the overlay closes the gap under FailClosed: {error}")
        });
        assert!(
            closed.warnings.is_empty(),
            "{relative_fixture}: the overlay leaves nothing to relax: {:?}",
            closed.warnings
        );

        assert_eq!(closed.inputs.len(), relaxed.inputs.len());
        assert_eq!(
            rc_bits(&closed.inputs),
            rc_bits(&relaxed.inputs),
            "{relative_fixture}: every boundary must assemble bit-identical RC under the overlay and the relaxed fallback"
        );
    }
}
