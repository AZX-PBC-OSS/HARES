//! The HPXML `<PartitionWallMass>` declaration: the interior partition
//! walls' area fraction and interior finish.
//!
//! The default gypsum board finish at the HPXML-default 0.5 in keeps the
//! shipped `Interior Wall` construction, so every committed fixture stays
//! bit-identical. A non-default gypsum thickness or a bare stud wall
//! synthesizes the symmetric material stack the RC assembly builds, using
//! the shipped `Envelope Materials.csv` physical constants. A finish type
//! HARES does not represent falls back to the shipped row with one warning.

use hares_physics::units as conv;
use hares_types::Warning;
use hares_types::normalize_ascii;

use super::HpxmlError;
use super::building::{MaterialLayer, XmlNode, units_attr};
use super::elements::*;

/// The physical constants of the shipped `Interior Wall` construction's
/// layers, from the `Interior Wall,Standard` rows of
/// `python/hares/defaults/envelope/Envelope Materials.csv`. A synthesized
/// partition wall reproduces that construction at the declared thickness.
const GYPSUM_CONDUCTIVITY_W_M_K: f64 = 0.16;
const GYPSUM_DENSITY_KG_M3: f64 = 801.0;
const GYPSUM_SPECIFIC_HEAT_J_KG_K: f64 = 837.4;
const STUD_CAVITY_THICKNESS_M: f64 = 0.0889;
const STUD_CAVITY_CONDUCTIVITY_W_M_K: f64 = 0.391803;
const STUD_CAVITY_DENSITY_KG_M3: f64 = 83.034;
const STUD_CAVITY_SPECIFIC_HEAT_J_KG_K: f64 = 1211.674;

/// HPXML's partition interior-finish thickness is inches by default
/// (`InteriorFinish/Thickness`; OCHRE `hpxml.py:757` reads the bare value
/// as inches).
const METERS_PER_INCH: f64 = 0.0254;
/// The HPXML default gypsum-board thickness, 0.5 in.
const DEFAULT_GYPSUM_THICKNESS_IN: f64 = 0.5;
/// The tolerance that treats a declared gypsum thickness as the default.
const GYPSUM_THICKNESS_TOLERANCE_IN: f64 = 1e-6;

/// The resolved partition wall: its area and the construction the
/// auto-generated `interior_wall` boundary takes.
pub(crate) struct PartitionWallMass {
    /// The partition area in m2: the conditioned floor area scaled by the
    /// declared `AreaFraction` (1.0 when absent). A zero area omits the
    /// boundary.
    pub(crate) area_m2: f64,
    /// The shipped LUT row the boundary takes, or `None` for a synthesized
    /// material stack.
    pub(crate) lut_boundary_name: Option<&'static str>,
    /// The synthesized symmetric material layers (empty for the LUT row).
    pub(crate) material_layers: Vec<MaterialLayer>,
    /// The fallback warning an unrepresented finish type raises.
    pub(crate) warning: Option<Warning>,
}

/// Resolve `Enclosure/extension/PartitionWallMass` against the conditioned
/// floor area.
///
/// An absent declaration is the shipped construction over the whole
/// conditioned floor area: `Interior Wall` with no material layers.
pub(crate) fn parse_partition_wall_mass(
    details: &XmlNode,
    conditioned_floor_area_m2: f64,
) -> Result<PartitionWallMass, HpxmlError> {
    let Some(partition) = details.path(&[&ENCLOSURE, &EXTENSION, &PARTITION_WALL_MASS]) else {
        return Ok(PartitionWallMass {
            area_m2: conditioned_floor_area_m2,
            lut_boundary_name: Some("Interior Wall"),
            material_layers: Vec::new(),
            warning: None,
        });
    };

    let area_fraction = parse_area_fraction(partition.child(&AREA_FRACTION))?;
    let area_m2 = conditioned_floor_area_m2 * area_fraction;
    if !area_m2.is_finite() {
        return Err(HpxmlError::Parse(
            format!(
                "PartitionWallMass/AreaFraction {area_fraction} overflows the partition area \
                 for a {conditioned_floor_area_m2} m2 conditioned floor area"
            )
            .into(),
        ));
    }
    let finish = parse_interior_finish(partition.child(&INTERIOR_FINISH))?;
    let (lut_boundary_name, material_layers, warning) = match finish {
        PartitionWallFinish::LutRow => (Some("Interior Wall"), Vec::new(), None),
        PartitionWallFinish::MaterialStack { gypsum_thickness_m } => {
            (None, material_stack(gypsum_thickness_m, area_m2), None)
        }
        PartitionWallFinish::Fallback { warning } => {
            (Some("Interior Wall"), Vec::new(), Some(warning))
        }
    };
    Ok(PartitionWallMass {
        area_m2,
        lut_boundary_name,
        material_layers,
        warning,
    })
}

/// The construction a declared finish selects.
enum PartitionWallFinish {
    /// The shipped `Interior Wall` LUT row: the default 0.5 in gypsum board.
    LutRow,
    /// A synthesized symmetric material stack: gypsum of the declared
    /// thickness on each face, or `None` for a bare stud wall.
    MaterialStack { gypsum_thickness_m: Option<f64> },
    /// An unrepresented finish type: the shipped row plus a warning.
    Fallback { warning: Warning },
}

fn parse_area_fraction(node: Option<&XmlNode>) -> Result<f64, HpxmlError> {
    let Some(node) = node else { return Ok(1.0) };
    let Some(value) = node.text_as_f64() else {
        return Err(HpxmlError::Parse(
            format!(
                "PartitionWallMass/AreaFraction has malformed or non-finite value '{}'",
                node.text.trim()
            )
            .into(),
        ));
    };
    if value < 0.0 {
        return Err(HpxmlError::Parse(
            format!("PartitionWallMass/AreaFraction must not be negative, got {value}").into(),
        ));
    }
    Ok(value)
}

fn parse_interior_finish(node: Option<&XmlNode>) -> Result<PartitionWallFinish, HpxmlError> {
    let Some(node) = node else {
        return Ok(PartitionWallFinish::LutRow);
    };
    let finish_type = node
        .child(&TYPE)
        .map(|type_node| normalize_ascii(&type_node.text))
        .filter(|finish| !finish.is_empty())
        .unwrap_or_else(|| "gypsum board".to_string());
    let thickness_m = parse_finish_thickness_m(node.child(&THICKNESS))?;
    if thickness_m == Some(0.0) {
        return Ok(PartitionWallFinish::MaterialStack {
            gypsum_thickness_m: None,
        });
    }

    match finish_type.as_str() {
        "gypsum board" => {
            let thickness_m = thickness_m.unwrap_or(DEFAULT_GYPSUM_THICKNESS_IN * METERS_PER_INCH);
            let thickness_in = thickness_m / METERS_PER_INCH;
            if (thickness_in - DEFAULT_GYPSUM_THICKNESS_IN).abs() <= GYPSUM_THICKNESS_TOLERANCE_IN {
                Ok(PartitionWallFinish::LutRow)
            } else {
                Ok(PartitionWallFinish::MaterialStack {
                    gypsum_thickness_m: Some(thickness_m),
                })
            }
        }
        "none" => Ok(PartitionWallFinish::MaterialStack {
            gypsum_thickness_m: None,
        }),
        other => Ok(PartitionWallFinish::Fallback {
            warning: Warning::new(
                "hpxml",
                format!(
                    "PartitionWallMass declares InteriorFinish/Type '{other}', which HARES does \
                     not represent; falling back to the shipped 'Interior Wall' construction. \
                     The declared finish's thermal mass is not modelled."
                ),
            ),
        }),
    }
}

/// Parse `<InteriorFinish><Thickness>` into meters.
///
/// A bare number and the `in`/`inch`/`inches` units are inches, the HPXML
/// default for a partition finish; `mm`, `cm`, `m` and `ft` are accepted
/// with their exact SI conversions. Malformed, non-finite, negative, or
/// unknown-unit text fails closed.
fn parse_finish_thickness_m(node: Option<&XmlNode>) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else { return Ok(None) };
    let Some(value) = node.text_as_f64() else {
        return Err(HpxmlError::Parse(
            format!(
                "PartitionWallMass/InteriorFinish/Thickness has malformed or non-finite value '{}'",
                node.text.trim()
            )
            .into(),
        ));
    };
    if value < 0.0 {
        return Err(HpxmlError::Parse(
            format!("PartitionWallMass/InteriorFinish/Thickness must not be negative, got {value}")
                .into(),
        ));
    }
    let meters = match units_attr(node).as_deref() {
        None | Some("in") | Some("inch") | Some("inches") => value * METERS_PER_INCH,
        Some("mm") | Some("millimeter") | Some("millimeters") => conv::length_mm_to_m(value),
        Some("cm") | Some("centimeter") | Some("centimeters") => conv::length_cm_to_m(value),
        Some("m") | Some("meter") | Some("meters") => value,
        Some("ft") | Some("feet") => conv::length_ft_to_m(value),
        Some(unit) => {
            return Err(HpxmlError::Parse(
                format!(
                    "PartitionWallMass/InteriorFinish/Thickness has unknown unit '{unit}'; \
                     expected one of in, inch, inches, mm, millimeter, millimeters, cm, \
                     centimeter, centimeters, m, meter, meters, ft, feet"
                )
                .into(),
            ));
        }
    };
    if !meters.is_finite() {
        return Err(HpxmlError::Parse(
            format!(
                "PartitionWallMass/InteriorFinish/Thickness value '{value}' overflows finite \
                 range after unit conversion"
            )
            .into(),
        ));
    }
    Ok(Some(meters))
}

/// The symmetric material stack: gypsum board on both faces around the stud
/// cavity, or the cavity alone for a bare stud wall.
fn material_stack(gypsum_thickness_m: Option<f64>, area_m2: f64) -> Vec<MaterialLayer> {
    let gypsum = |thickness_m: f64| MaterialLayer {
        thickness_m,
        conductivity_w_m_k: GYPSUM_CONDUCTIVITY_W_M_K,
        density_kg_m3: GYPSUM_DENSITY_KG_M3,
        specific_heat_j_kg_k: GYPSUM_SPECIFIC_HEAT_J_KG_K,
        area_m2,
    };
    let stud_cavity = MaterialLayer {
        thickness_m: STUD_CAVITY_THICKNESS_M,
        conductivity_w_m_k: STUD_CAVITY_CONDUCTIVITY_W_M_K,
        density_kg_m3: STUD_CAVITY_DENSITY_KG_M3,
        specific_heat_j_kg_k: STUD_CAVITY_SPECIFIC_HEAT_J_KG_K,
        area_m2,
    };
    match gypsum_thickness_m {
        Some(thickness_m) => vec![gypsum(thickness_m), stud_cavity, gypsum(thickness_m)],
        None => vec![stud_cavity],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn element(name: &str, text: &str) -> XmlNode {
        XmlNode {
            name: name.to_string(),
            attrs: HashMap::new(),
            text: text.to_string(),
            children: Vec::new(),
        }
    }

    fn with_units(name: &str, text: &str, units: &str) -> XmlNode {
        let mut node = element(name, text);
        node.attrs.insert("units".to_string(), units.to_string());
        node
    }

    fn interior_finish(finish_type: Option<&str>, thickness: Option<XmlNode>) -> XmlNode {
        let mut node = element("InteriorFinish", "");
        if let Some(finish_type) = finish_type {
            node.children.push(element("Type", finish_type));
        }
        if let Some(thickness) = thickness {
            node.children.push(thickness);
        }
        node
    }

    #[test]
    fn thickness_defaults_bare_numbers_to_inches() {
        let parsed = parse_finish_thickness_m(Some(&element("Thickness", "0.25")))
            .expect("a bare thickness parses");
        assert!((parsed.expect("a value") - 0.25 * 0.0254).abs() < 1e-12);
    }

    #[test]
    fn thickness_accepts_each_declared_unit() {
        // Each row is a distinct length declared in its own unit, all of
        // them 0.5 in expressed in the unit the parser reads.
        for (text, units, expected_m) in [
            ("0.5", "in", 0.5 * 0.0254),
            ("0.5", "inch", 0.5 * 0.0254),
            ("0.5", "inches", 0.5 * 0.0254),
            ("12.7", "mm", 12.7e-3),
            ("12.7", "millimeter", 12.7e-3),
            ("12.7", "millimeters", 12.7e-3),
            ("1.27", "cm", 1.27e-2),
            ("1.27", "centimeter", 1.27e-2),
            ("1.27", "centimeters", 1.27e-2),
            ("0.0127", "m", 0.0127),
            ("0.0127", "meter", 0.0127),
            ("0.0127", "meters", 0.0127),
            ("0.041666666666666664", "ft", 0.0127),
            ("0.041666666666666664", "feet", 0.0127),
        ] {
            let parsed = parse_finish_thickness_m(Some(&with_units("Thickness", text, units)))
                .expect("thickness parses");
            assert!(
                (parsed.expect("a value") - expected_m).abs() < 1e-9,
                "{text} {units}"
            );
        }
    }

    #[test]
    fn thickness_rejects_malformed_non_finite_negative_and_unknown_units() {
        assert!(parse_finish_thickness_m(Some(&element("Thickness", "thick"))).is_err());
        assert!(parse_finish_thickness_m(Some(&element("Thickness", "nan"))).is_err());
        assert!(parse_finish_thickness_m(Some(&element("Thickness", "-0.5"))).is_err());
        assert!(
            parse_finish_thickness_m(Some(&with_units("Thickness", "0.5", "furlongs"))).is_err()
        );
    }

    #[test]
    fn area_fraction_defaults_to_one_and_rejects_bad_values() {
        assert_eq!(parse_area_fraction(None).expect("absent"), 1.0);
        assert_eq!(
            parse_area_fraction(Some(&element("AreaFraction", "0.5"))).expect("present"),
            0.5
        );
        assert!(parse_area_fraction(Some(&element("AreaFraction", "half"))).is_err());
        assert!(parse_area_fraction(Some(&element("AreaFraction", "inf"))).is_err());
        assert!(parse_area_fraction(Some(&element("AreaFraction", "-0.1"))).is_err());
    }

    #[test]
    fn default_gypsum_board_keeps_the_shipped_lut_row() {
        for node in [
            interior_finish(Some("gypsum board"), None),
            interior_finish(None, Some(element("Thickness", "0.5"))),
            interior_finish(Some("GYPSUM BOARD"), Some(element("Thickness", "0.5"))),
            interior_finish(
                Some("gypsum board"),
                Some(element("Thickness", "0.5000005")),
            ),
            interior_finish(
                Some("gypsum board"),
                Some(element("Thickness", "0.4999995")),
            ),
        ] {
            assert!(matches!(
                parse_interior_finish(Some(&node)).expect("finish parses"),
                PartitionWallFinish::LutRow
            ));
        }
        assert!(matches!(
            parse_interior_finish(None).expect("absent finish"),
            PartitionWallFinish::LutRow
        ));
    }

    #[test]
    fn non_default_gypsum_and_bare_stud_synthesize_stacks() {
        let gypsum = parse_interior_finish(Some(&interior_finish(
            Some("gypsum board"),
            Some(element("Thickness", "0.25")),
        )))
        .expect("finish parses");
        match gypsum {
            PartitionWallFinish::MaterialStack {
                gypsum_thickness_m: Some(thickness_m),
            } => assert!((thickness_m - 0.25 * 0.0254).abs() < 1e-12),
            _ => panic!("a non-default gypsum thickness must synthesize a stack"),
        }

        let bare = parse_interior_finish(Some(&interior_finish(
            Some("none"),
            Some(element("Thickness", "0.5")),
        )))
        .expect("finish parses");
        assert!(matches!(
            bare,
            PartitionWallFinish::MaterialStack {
                gypsum_thickness_m: None
            }
        ));

        let zero_gypsum = parse_interior_finish(Some(&interior_finish(
            Some("gypsum board"),
            Some(element("Thickness", "0")),
        )))
        .expect("finish parses");
        assert!(matches!(
            zero_gypsum,
            PartitionWallFinish::MaterialStack {
                gypsum_thickness_m: None
            }
        ));
    }

    #[test]
    fn unrepresented_finish_falls_back_with_a_warning() {
        for finish in ["wood", "plaster", "gypsum composite board", "other"] {
            let parsed = parse_interior_finish(Some(&interior_finish(Some(finish), None)))
                .expect("finish parses");
            match parsed {
                PartitionWallFinish::Fallback { warning } => {
                    assert_eq!(&*warning.source, "hpxml");
                    assert!(
                        warning.message.contains("PartitionWallMass")
                            && warning.message.contains(finish),
                        "the warning must name PartitionWallMass and '{finish}': {}",
                        warning.message
                    );
                }
                _ => panic!("an unrepresented finish '{finish}' must fall back"),
            }
        }
    }

    #[test]
    fn material_stack_matches_the_shipped_interior_wall_constants() {
        let stack = material_stack(Some(0.25 * METERS_PER_INCH), 12.0);
        assert_eq!(stack.len(), 3);
        assert!((stack[1].thickness_m - STUD_CAVITY_THICKNESS_M).abs() < 1e-12);
        assert!((stack[1].conductivity_w_m_k - STUD_CAVITY_CONDUCTIVITY_W_M_K).abs() < 1e-12);
        for face in [&stack[0], &stack[2]] {
            assert!((face.thickness_m - 0.25 * METERS_PER_INCH).abs() < 1e-12);
            assert!((face.conductivity_w_m_k - GYPSUM_CONDUCTIVITY_W_M_K).abs() < 1e-12);
            assert!((face.density_kg_m3 - GYPSUM_DENSITY_KG_M3).abs() < 1e-12);
            assert!((face.specific_heat_j_kg_k - GYPSUM_SPECIFIC_HEAT_J_KG_K).abs() < 1e-12);
        }

        let bare = material_stack(None, 12.0);
        assert_eq!(bare.len(), 1);
        assert!((bare[0].thickness_m - STUD_CAVITY_THICKNESS_M).abs() < 1e-12);
    }
}
