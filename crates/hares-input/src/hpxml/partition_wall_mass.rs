//! The HPXML `<PartitionWallMass>` declaration: the interior partition
//! walls' area fraction and interior finish.
//!
//! The default gypsum board finish at the HPXML-default 0.5 in keeps the
//! shipped `Interior Wall` construction, so every committed fixture stays
//! bit-identical. A non-default gypsum thickness or a bare stud wall is
//! carried as a [`PartitionWallFinish`] that the boundary conversion derives
//! from the loaded `Interior Wall,Standard` LUT rows, so an override of those
//! rows reaches every partition shape rather than a hand-copied constant. A
//! finish type HARES does not represent falls back to the shipped row with
//! one warning.

use hares_physics::units as conv;
use hares_types::Warning;
use hares_types::normalize_ascii;

use super::HpxmlError;
use super::building::{XmlNode, units_attr};
use super::elements::*;

/// HPXML's partition interior-finish thickness is inches by default
/// (`InteriorFinish/Thickness`; OCHRE `hpxml.py:757` reads the bare value
/// as inches).
const METERS_PER_INCH: f64 = 0.0254;
/// The HPXML default gypsum-board thickness, 0.5 in.
const DEFAULT_GYPSUM_THICKNESS_IN: f64 = 0.5;
/// The tolerance that treats a declared gypsum thickness as the default.
const GYPSUM_THICKNESS_TOLERANCE_IN: f64 = 1e-6;

/// A partition interior finish HARES models as a non-default construction.
///
/// The construction's physical layers come from the loaded
/// `Interior Wall,Standard` LUT rows at boundary conversion time, so an
/// override of those rows drives every variant. The variant carries only the
/// declaration the LUT rows cannot: the face thickness or its absence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PartitionWallFinish {
    /// Gypsum board of the declared thickness on each face, around the
    /// construction's core layer.
    GypsumBoard { thickness_m: f64 },
    /// The construction's core layer alone: no gypsum face.
    BareStud,
}

/// The resolved partition wall: its area and the construction the
/// auto-generated `interior_wall` boundary takes.
pub(crate) struct PartitionWallMass {
    /// The partition area in m2: the conditioned floor area scaled by the
    /// declared `AreaFraction` (1.0 when absent). A zero area omits the
    /// boundary.
    pub(crate) area_m2: f64,
    /// The non-default finish the boundary carries, or `None` for the
    /// shipped `Interior Wall` LUT row.
    pub(crate) partition_finish: Option<PartitionWallFinish>,
    /// The fallback warning an unrepresented finish type raises.
    pub(crate) warning: Option<Warning>,
}

/// Resolve `Enclosure/extension/PartitionWallMass` against the conditioned
/// floor area.
///
/// An absent declaration is the shipped construction over the whole
/// conditioned floor area: the `Interior Wall` LUT row with no finish
/// override.
pub(crate) fn parse_partition_wall_mass(
    details: &XmlNode,
    conditioned_floor_area_m2: f64,
) -> Result<PartitionWallMass, HpxmlError> {
    let Some(partition) = details.path(&[&ENCLOSURE, &EXTENSION, &PARTITION_WALL_MASS]) else {
        return Ok(PartitionWallMass {
            area_m2: conditioned_floor_area_m2,
            partition_finish: None,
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
    let (partition_finish, warning) = parse_interior_finish(partition.child(&INTERIOR_FINISH))?;
    Ok(PartitionWallMass {
        area_m2,
        partition_finish,
        warning,
    })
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

/// The finish a declared `<InteriorFinish>` selects, and the fallback warning
/// an unrepresented type raises. `(None, None)` is the shipped row; the
/// warning is present only on the fallback.
fn parse_interior_finish(
    node: Option<&XmlNode>,
) -> Result<(Option<PartitionWallFinish>, Option<Warning>), HpxmlError> {
    let Some(node) = node else {
        return Ok((None, None));
    };
    let finish_type = node
        .child(&TYPE)
        .map(|type_node| normalize_ascii(&type_node.text))
        .filter(|finish| !finish.is_empty())
        .unwrap_or_else(|| "gypsum board".to_string());
    let thickness_m = parse_finish_thickness_m(node.child(&THICKNESS))?;
    if thickness_m == Some(0.0) {
        return Ok((Some(PartitionWallFinish::BareStud), None));
    }

    match finish_type.as_str() {
        "gypsum board" => {
            let thickness_m = thickness_m.unwrap_or(DEFAULT_GYPSUM_THICKNESS_IN * METERS_PER_INCH);
            let thickness_in = thickness_m / METERS_PER_INCH;
            if (thickness_in - DEFAULT_GYPSUM_THICKNESS_IN).abs() <= GYPSUM_THICKNESS_TOLERANCE_IN {
                Ok((None, None))
            } else {
                Ok((Some(PartitionWallFinish::GypsumBoard { thickness_m }), None))
            }
        }
        "none" => Ok((Some(PartitionWallFinish::BareStud), None)),
        other => Ok((
            None,
            Some(Warning::new(
                "hpxml",
                format!(
                    "PartitionWallMass declares InteriorFinish/Type '{other}', which HARES does \
                     not represent; falling back to the shipped 'Interior Wall' construction. \
                     The declared finish's thermal mass is not modelled."
                ),
            )),
        )),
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
            assert_eq!(
                parse_interior_finish(Some(&node)).expect("finish parses"),
                (None, None)
            );
        }
        assert_eq!(
            parse_interior_finish(None).expect("absent finish"),
            (None, None)
        );
    }

    #[test]
    fn non_default_gypsum_and_bare_stud_carry_the_finish() {
        let gypsum = parse_interior_finish(Some(&interior_finish(
            Some("gypsum board"),
            Some(element("Thickness", "0.25")),
        )))
        .expect("finish parses");
        match gypsum {
            (Some(PartitionWallFinish::GypsumBoard { thickness_m }), None) => {
                assert!((thickness_m - 0.25 * 0.0254).abs() < 1e-12);
            }
            other => panic!("a non-default gypsum thickness must carry the finish: {other:?}"),
        }

        let bare = parse_interior_finish(Some(&interior_finish(
            Some("none"),
            Some(element("Thickness", "0.5")),
        )))
        .expect("finish parses");
        assert_eq!(bare, (Some(PartitionWallFinish::BareStud), None));

        let zero_gypsum = parse_interior_finish(Some(&interior_finish(
            Some("gypsum board"),
            Some(element("Thickness", "0")),
        )))
        .expect("finish parses");
        assert_eq!(zero_gypsum, (Some(PartitionWallFinish::BareStud), None));
    }

    #[test]
    fn unrepresented_finish_falls_back_with_a_warning() {
        for finish in ["wood", "plaster", "gypsum composite board", "other"] {
            let (partition_finish, warning) =
                parse_interior_finish(Some(&interior_finish(Some(finish), None)))
                    .expect("finish parses");
            assert_eq!(partition_finish, None);
            let warning = warning.unwrap_or_else(|| {
                panic!("an unrepresented finish '{finish}' must fall back with a warning")
            });
            assert_eq!(&*warning.source, "hpxml");
            assert!(
                warning.message.contains("PartitionWallMass") && warning.message.contains(finish),
                "the warning must name PartitionWallMass and '{finish}': {}",
                warning.message
            );
        }
    }
}
