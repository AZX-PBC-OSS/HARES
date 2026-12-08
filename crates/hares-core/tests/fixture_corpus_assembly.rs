//! The committed fixture corpus parses through the production HPXML entry
//! point and resolves its envelope boundary inputs through the real conversion
//! path. Every committed document that the parser accepts resolves its boundary
//! inputs, so a party-surface or partition-wall change that breaks one document
//! cannot ship while the per-fixture oracles stay green.

use std::path::{Path, PathBuf};

use hares_core::dwelling::building_to_boundary_inputs;
use hares_input::DefaultsStore;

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
