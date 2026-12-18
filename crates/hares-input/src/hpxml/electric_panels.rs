//! HPXML electric service panel parsing.
//!
//! HPXML declares a building's service panels under
//! `BuildingDetails/Systems/ElectricPanels`. HARES reads only the direct
//! `<ElectricPanel>` children: the branch circuits nested under a panel
//! carry their own `<Voltage>` and `<MaxCurrentRating>` elements describing
//! individual circuits, not the service, and are never consumed.
//!
//! A missing `<MaxCurrentRating>` stays `None`. HPXML declares no default
//! and the 200 A folk default would silently mis-size every downstream
//! headroom calculation, so the parser never fabricates one.

use super::HpxmlError;
use super::building::XmlNode;
use super::elements::*;

/// One HPXML `<ElectricPanel>`: a service panel's identity and the
/// ampacity declaration the dwelling's electrical service resolution
/// consumes.
#[derive(Debug, Clone, PartialEq)]
pub struct ElectricPanel {
    /// The panel's `SystemIdentifier/@id`, when declared.
    pub system_id: Option<String>,
    /// The panel's nominal service voltage in volts: `Some(120.0)` or
    /// `Some(240.0)` when the document declares a `<Voltage>` (any other
    /// value fails the parse), `None` when it declares none.
    pub voltage_v: Option<f64>,
    /// The panel's `<MaxCurrentRating>` in amperes: `None` when the
    /// document declares none. Never defaulted.
    pub max_current_rating_a: Option<u32>,
}

/// Read the building's electric service panels, in document order.
///
/// An absent `<ElectricPanels>` container is an empty `Vec`, not an error.
/// A present panel with a malformed `<MaxCurrentRating>` or a `<Voltage>`
/// outside the {120 V, 240 V} nominal set fails the parse.
pub(super) fn extract_electric_panels(details: &XmlNode) -> Result<Vec<ElectricPanel>, HpxmlError> {
    let Some(panels) = details.path(&[&SYSTEMS, &ELECTRIC_PANELS]) else {
        return Ok(Vec::new());
    };
    panels
        .children_named(&ELECTRIC_PANEL)
        .map(parse_electric_panel)
        .collect()
}

/// Parse one direct-child `<ElectricPanel>`.
fn parse_electric_panel(node: &XmlNode) -> Result<ElectricPanel, HpxmlError> {
    let system_id = super::xml_helpers::element_id(node);
    let panel_id = system_id.clone().unwrap_or_else(|| "unknown".to_string());
    let voltage_v = match node.child(&VOLTAGE) {
        Some(voltage) => {
            let value = voltage
                .text_as_f64()
                .map_err(|_| super::xml_helpers::malformed_child_numeric(node, voltage))?;
            if value != 120.0 && value != 240.0 {
                return Err(HpxmlError::InvalidField {
                    path: "Systems/ElectricPanels/ElectricPanel/Voltage",
                    system_kind: "ElectricPanel",
                    system_id: panel_id.clone(),
                    value_received: voltage.text.trim().to_string(),
                    reason: "the service panel's nominal voltage must be 120 or 240 V".into(),
                });
            }
            Some(value)
        }
        None => None,
    };
    let max_current_rating_a = match node.child(&MAX_CURRENT_RATING) {
        Some(rating) => Some(parse_max_current_rating(node, rating, &panel_id)?),
        None => None,
    };
    Ok(ElectricPanel {
        system_id,
        voltage_v,
        max_current_rating_a,
    })
}

/// Parse a `<MaxCurrentRating>` decimal string into whole amperes.
///
/// ResStock emits integer ampacities in decimal form (`"200.0"`), which
/// `str::parse::<u32>` rejects, so the value is parsed as `f64` and
/// accepted only when it is finite, positive, an exact integer and within
/// the `u32` range. Anything else fails closed rather than truncating.
fn parse_max_current_rating(
    parent: &XmlNode,
    node: &XmlNode,
    panel_id: &str,
) -> Result<u32, HpxmlError> {
    let value = node
        .text_as_f64()
        .map_err(|_| super::xml_helpers::malformed_child_numeric(parent, node))?;
    if !(value > 0.0 && value.fract() == 0.0 && value <= u32::MAX as f64) {
        return Err(HpxmlError::InvalidField {
            path: "Systems/ElectricPanels/ElectricPanel/MaxCurrentRating",
            system_kind: "ElectricPanel",
            system_id: panel_id.to_string(),
            value_received: node.text.trim().to_string(),
            reason: "the service panel's maximum current rating must be a positive \
                     whole number of amperes within the u32 range"
                .into(),
        });
    }
    Ok(value as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;

    fn panels(xml: &str) -> Result<Vec<ElectricPanel>, HpxmlError> {
        let root = parse_xml_document(&format!(
            "<HPXML><Building><BuildingDetails>{xml}</BuildingDetails>\
             </Building></HPXML>"
        ))
        .expect("the test document must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("the test document carries BuildingDetails");
        extract_electric_panels(details)
    }

    fn panel_xml(voltage: &str, rating: &str) -> String {
        format!(
            "<Systems><ElectricPanels><ElectricPanel>\
             <SystemIdentifier id='ElectricPanel1'/>\
             <Voltage>{voltage}</Voltage>\
             <MaxCurrentRating>{rating}</MaxCurrentRating>\
             </ElectricPanel></ElectricPanels></Systems>"
        )
    }

    #[test]
    fn an_absent_panels_container_is_no_panels() {
        assert_eq!(
            panels("").expect("an absent container is empty"),
            Vec::new()
        );
        assert_eq!(
            panels("<Systems><Photovoltaics/></Systems>")
                .expect("no ElectricPanels container is empty"),
            Vec::new()
        );
    }

    #[test]
    fn a_panel_parses_its_id_voltage_and_rating() {
        let parsed = panels(&panel_xml("240", "200.0")).expect("a well-formed panel");
        assert_eq!(
            parsed,
            vec![ElectricPanel {
                system_id: Some("ElectricPanel1".to_string()),
                voltage_v: Some(240.0),
                max_current_rating_a: Some(200),
            }]
        );
    }

    #[test]
    fn a_missing_rating_or_voltage_stays_none() {
        let parsed = panels(
            "<Systems><ElectricPanels><ElectricPanel>\
             <SystemIdentifier id='ElectricPanel1'/></ElectricPanel>\
             </ElectricPanels></Systems>",
        )
        .expect("a panel without optional children");
        assert_eq!(parsed[0].voltage_v, None);
        assert_eq!(parsed[0].max_current_rating_a, None);
    }

    #[test]
    fn panels_parse_in_document_order() {
        let parsed = panels(
            "<Systems><ElectricPanels>\
             <ElectricPanel><SystemIdentifier id='Panel1'/>\
             <MaxCurrentRating>100.0</MaxCurrentRating></ElectricPanel>\
             <ElectricPanel><SystemIdentifier id='Panel2'/>\
             <Voltage>120</Voltage>\
             <MaxCurrentRating>125.0</MaxCurrentRating></ElectricPanel>\
             </ElectricPanels></Systems>",
        )
        .expect("two well-formed panels");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].system_id.as_deref(), Some("Panel1"));
        assert_eq!(parsed[0].max_current_rating_a, Some(100));
        assert_eq!(parsed[1].system_id.as_deref(), Some("Panel2"));
        assert_eq!(parsed[1].voltage_v, Some(120.0));
        assert_eq!(parsed[1].max_current_rating_a, Some(125));
    }

    #[test]
    fn a_malformed_rating_fails_closed() {
        let err = panels(&panel_xml("240", "abc")).expect_err("non-numeric text must fail");
        assert!(matches!(&err, HpxmlError::Parse(_)));
        let message = err.to_string();
        for expected in ["MaxCurrentRating", "ElectricPanel1", "abc"] {
            assert!(
                message.contains(expected),
                "the error names {expected}, got: {message}"
            );
        }
    }

    #[test]
    fn a_malformed_voltage_fails_closed() {
        let err = panels(&panel_xml("abc", "100.0")).expect_err("non-numeric text must fail");
        assert!(matches!(&err, HpxmlError::Parse(_)));
        let message = err.to_string();
        for expected in ["Voltage", "ElectricPanel1", "abc"] {
            assert!(
                message.contains(expected),
                "the error names {expected}, got: {message}"
            );
        }
    }

    #[test]
    fn a_non_finite_rating_fails_closed() {
        // `f64::from_str` accepts these spellings; a panel carrying one
        // must fail the parse rather than read as absent or truncated.
        for rating in ["nan", "inf", "-inf", "infinity"] {
            let err = panels(&panel_xml("240", rating)).expect_err("non-finite text must fail");
            assert!(
                err.to_string().contains("MaxCurrentRating"),
                "the error names the element, got: {err}"
            );
        }
    }

    #[test]
    fn a_zero_or_negative_rating_fails_closed() {
        for rating in ["0.0", "-0.0", "-100.0"] {
            let err =
                panels(&panel_xml("240", rating)).expect_err("a non-positive rating must fail");
            assert!(
                err.to_string().contains("positive"),
                "the error names the violated rule, got: {err}"
            );
        }
    }

    #[test]
    fn a_fractional_rating_fails_closed() {
        let err = panels(&panel_xml("240", "100.5")).expect_err("a fractional ampacity must fail");
        assert!(
            err.to_string().contains("whole number"),
            "the error names the violated rule, got: {err}"
        );
    }

    #[test]
    fn an_out_of_range_rating_fails_closed() {
        let err =
            panels(&panel_xml("240", "5000000000.0")).expect_err("beyond the u32 range must fail");
        assert!(
            err.to_string().contains("u32"),
            "the error names the violated rule, got: {err}"
        );
    }

    #[test]
    fn a_voltage_outside_the_nominal_set_fails_closed() {
        for voltage in ["208", "120.5", "0", "-240"] {
            let err = panels(&panel_xml(voltage, "100.0"))
                .expect_err("a voltage outside {120, 240} must fail");
            assert!(
                err.to_string().contains("Voltage"),
                "the error names the element, got: {err}"
            );
        }
    }

    #[test]
    fn decimal_voltage_and_rating_spellings_parse() {
        let parsed = panels(&panel_xml("120.0", "125.0")).expect("decimal spellings");
        assert_eq!(parsed[0].voltage_v, Some(120.0));
        assert_eq!(parsed[0].max_current_rating_a, Some(125));
    }

    #[test]
    fn branch_circuit_children_do_not_leak_into_the_panel_fields() {
        let parsed = panels(
            "<Systems><ElectricPanels><ElectricPanel>\
             <SystemIdentifier id='ElectricPanel1'/>\
             <Voltage>240</Voltage>\
             <MaxCurrentRating>200.0</MaxCurrentRating>\
             <BranchCircuits><BranchCircuit>\
             <SystemIdentifier id='BranchCircuit1'/>\
             <Voltage>120</Voltage>\
             <MaxCurrentRating>20.0</MaxCurrentRating>\
             </BranchCircuit></BranchCircuits>\
             </ElectricPanel></ElectricPanels></Systems>",
        )
        .expect("a panel with branch circuits");
        assert_eq!(parsed[0].voltage_v, Some(240.0));
        assert_eq!(parsed[0].max_current_rating_a, Some(200));
    }

    #[test]
    fn branch_circuit_children_do_not_supply_missing_panel_fields() {
        let parsed = panels(
            "<Systems><ElectricPanels><ElectricPanel>\
             <SystemIdentifier id='ElectricPanel1'/>\
             <BranchCircuits><BranchCircuit>\
             <SystemIdentifier id='BranchCircuit1'/>\
             <Voltage>120</Voltage>\
             <MaxCurrentRating>20.0</MaxCurrentRating>\
             </BranchCircuit></BranchCircuits>\
             </ElectricPanel></ElectricPanels></Systems>",
        )
        .expect("a panel with only branch-circuit ratings");
        assert_eq!(parsed[0].voltage_v, None);
        assert_eq!(parsed[0].max_current_rating_a, None);
    }

    /// The whole ResStock 2025.1 corpus declares one 240 V panel per home
    /// and its ampacity histogram moves only with a fixture update. The
    /// ratings arrive as decimal strings (`"200.0"`), so the histogram
    /// also proves the decimal-string parsing end to end through the real
    /// document parser.
    #[test]
    fn the_resstock_corpus_declares_the_expected_rating_histogram() {
        let fixture_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/resstock/2025.1");
        let mut fixtures = Vec::new();
        collect_hpxml(&fixture_root, &mut fixtures);
        assert_eq!(
            fixtures.len(),
            24,
            "the corpus size moves with a fixture update"
        );

        let mut histogram: std::collections::BTreeMap<u32, usize> =
            std::collections::BTreeMap::new();
        for fixture in &fixtures {
            let xml = std::fs::read_to_string(fixture).expect("fixture reads");
            let building = crate::hpxml::parse_hpxml_str(&xml)
                .unwrap_or_else(|err| panic!("{} parses: {err}", fixture.display()));
            let mut panel = building.electric_panels;
            assert_eq!(
                panel.len(),
                1,
                "{} declares exactly one panel",
                fixture.display()
            );
            let panel = panel.remove(0);
            assert_eq!(panel.voltage_v, Some(240.0), "{}", fixture.display());
            let rating = panel
                .max_current_rating_a
                .unwrap_or_else(|| panic!("{} rates its panel", fixture.display()));
            *histogram.entry(rating).or_default() += 1;
        }
        assert_eq!(
            histogram,
            std::collections::BTreeMap::from([(100, 11), (125, 7), (200, 5), (300, 1)])
        );
    }

    fn collect_hpxml(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_hpxml(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "xml") {
                out.push(path);
            }
        }
        out.sort();
    }
}
