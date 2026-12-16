//! HPXML slab thermal specification parsing.
//!
//! One `<Slab>` resolves to a self-contained SI [`SlabThermalSpec`] carrying
//! the burial depth, exposed perimeter, thickness, carpet and insulation
//! properties, and the connected foundation wall's effective thickness. The
//! burial depth and wall thickness come from the `<FoundationWall>`s that
//! share the slab's space (OpenStudio-HPXML `Slab.connected_foundation_walls`
//! and `Defaults.apply_slabs`), length-weighted across the exposed perimeter
//! with the walkout remainder at zero depth. A slab with no connected
//! ground-coupled wall uses its own `<DepthBelowGrade>` and the no-wall
//! thickness default, so a `0.0 ft` garage slab never inherits a basement
//! wall's depth.

use hares_physics::ground::{
    ISO13370_CONNECTED_WALL_THICKNESS_M, ISO13370_DEFAULT_SLAB_THICKNESS_M,
    ISO13370_DEFAULT_WALL_THICKNESS_M,
};
use hares_physics::units::length_in_to_m;
use hares_types::normalize_ascii;

use super::HpxmlError;
use super::building::{ValueKind, XmlNode, parse_value_with_units, units_attr};
use super::elements::*;
use super::xml_helpers::{element_id, xs_boolean};

/// The fallback foundation wall height when `<Height>` is absent: one foot,
/// HPXML's length unit for the element.
const DEFAULT_FOUNDATION_WALL_HEIGHT_M: f64 = 0.3048;

/// The default carpet fraction of a conditioned finished slab.
const DEFAULT_CONDITIONED_CARPET_FRACTION: f64 = 0.8;

/// The default carpet resistance of a conditioned finished slab, R-2 in IP.
const DEFAULT_CONDITIONED_CARPET_R_M2_K_W: f64 = 0.352_220;

/// The SI thermal and geometric description of one HPXML `<Slab>`.
///
/// Populated only for slab boundaries. Every field is SI; a field the
/// document does not declare carries the OpenStudio-HPXML default rather
/// than a sentinel.
#[derive(Debug, Clone, PartialEq)]
pub struct SlabThermalSpec {
    /// Normalized HPXML space that connects this slab to its foundation walls.
    /// `None` for a programmatic spec, whose consumer falls back to its zone.
    pub connected_space: Option<String>,
    /// Depth of the floor below the ground surface `[m]`; 0 for slab-on-grade.
    pub burial_depth_m: f64,
    /// Exposed perimeter `[m]`; the declared `<ExposedPerimeter>`/`<Perimeter>`
    /// or the `4 * sqrt(area)` square-plan approximation.
    pub exposed_perimeter_m: f64,
    /// Slab thickness `[m]`; 0 for a vented or unvented crawlspace dirt floor.
    pub thickness_m: f64,
    /// Fraction of the floor covered by carpet in `[0, 1]`.
    pub carpet_fraction: f64,
    /// Rated carpet thermal resistance [m^2*K/W].
    pub carpet_r_m2_k_w: f64,
    /// Rated perimeter (vertical edge) insulation resistance [m^2*K/W].
    pub perimeter_insulation_r_m2_k_w: f64,
    /// Perimeter insulation depth below the slab `[m]`.
    pub perimeter_insulation_depth_m: f64,
    /// Rated under-slab insulation resistance [m^2*K/W].
    pub under_slab_insulation_r_m2_k_w: f64,
    /// Under-slab insulation width inward from the perimeter `[m]`.
    pub under_slab_insulation_width_m: f64,
    /// Whether the under-slab insulation spans the entire slab.
    pub under_slab_insulation_spans_entire_slab: bool,
    /// Rated exterior horizontal insulation resistance [m^2*K/W].
    pub exterior_horizontal_insulation_r_m2_k_w: f64,
    /// Exterior horizontal insulation width outward from the perimeter `[m]`.
    pub exterior_horizontal_insulation_width_m: f64,
    /// Effective foundation wall thickness `[m]`: the length-weighted mean of
    /// the connected ground-coupled walls' thicknesses, or the no-wall default.
    pub wall_thickness_m: f64,
}

/// The geometry of one `<FoundationWall>` the slab resolution reads.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct FoundationWallGeometry {
    /// Normalized `<InteriorAdjacentTo>`.
    pub interior_adjacent_to: String,
    /// Normalized `<ExteriorAdjacentTo>`.
    pub exterior_adjacent_to: String,
    /// Gross wall area `[m^2]`: `<Area>`, else `Length * Height`.
    pub gross_area_m2: f64,
    /// The height the area scale and weighting use: the declared height, else
    /// one foot.
    pub effective_height_m: f64,
    /// `<DepthBelowGrade>` `[m]`, defaulting to the effective height.
    pub depth_below_grade_m: f64,
    /// `<Thickness>` `[m]` (inches), defaulting to the connected-wall
    /// thickness.
    pub thickness_m: f64,
}

impl FoundationWallGeometry {
    /// Parse and validate one `<FoundationWall>`.
    ///
    /// `<Thickness>` and `<Height>`/`<DepthBelowGrade>` are read in HPXML's
    /// units (thickness in inches, the other two in feet). A non-positive
    /// height, a negative `DepthBelowGrade`, or a depth above the (defaulted)
    /// wall height fails closed naming the wall.
    pub(super) fn parse(node: &XmlNode) -> Result<Self, HpxmlError> {
        let id = element_id(node);
        let interior_adjacent_to = adjacency(node, &INTERIOR_ADJACENT_TO);
        let exterior_adjacent_to = adjacency(node, &EXTERIOR_ADJACENT_TO);

        let height_m = parse_value_with_units(node.child(&HEIGHT), ValueKind::Length)?;
        let effective_height_m = height_m.unwrap_or(DEFAULT_FOUNDATION_WALL_HEIGHT_M);
        let depth_below_grade_m =
            parse_value_with_units(node.child(&DEPTH_BELOW_GRADE), ValueKind::Length)?
                .unwrap_or(effective_height_m);
        validate_depth(node, id.as_deref(), depth_below_grade_m, effective_height_m)?;

        let gross_area_m2 = match parse_value_with_units(node.child(&AREA), ValueKind::Area)? {
            Some(area) => area,
            None => {
                let length = parse_value_with_units(node.child(&LENGTH), ValueKind::Length)?;
                length.unwrap_or(0.0) * effective_height_m
            }
        };

        let thickness_m = parse_inch_length(node.child(&THICKNESS))?
            .unwrap_or(ISO13370_CONNECTED_WALL_THICKNESS_M);

        Ok(Self {
            interior_adjacent_to,
            exterior_adjacent_to,
            gross_area_m2,
            effective_height_m,
            depth_below_grade_m,
            thickness_m,
        })
    }
}

/// Fail closed when the declared burial depth is negative or exceeds the
/// wall's (defaulted) height.
fn validate_depth(
    node: &XmlNode,
    id: Option<&str>,
    depth_below_grade_m: f64,
    height_m: f64,
) -> Result<(), HpxmlError> {
    if !height_m.is_finite() || height_m <= 0.0 {
        return Err(HpxmlError::InvalidField {
            path: "FoundationWall/Height",
            system_kind: "FoundationWall",
            system_id: id.unwrap_or("unknown").to_string(),
            value_received: height_m.to_string(),
            reason: "the wall height must be finite and positive".into(),
        });
    }
    if depth_below_grade_m >= 0.0 && depth_below_grade_m <= height_m {
        return Ok(());
    }
    Err(HpxmlError::InvalidField {
        path: "FoundationWall/DepthBelowGrade",
        system_kind: "FoundationWall",
        system_id: id.unwrap_or("unknown").to_string(),
        value_received: depth_below_grade_m.to_string(),
        reason: format!(
            "the burial depth must lie in [0, Height = {height_m} m]; the wall's own \
             <Height> is {}",
            if node.child(&HEIGHT).is_some() {
                "declared"
            } else {
                "absent, defaulting to one foot"
            }
        )
        .into(),
    })
}

/// The normalized adjacency text of the child `element`, empty when absent.
fn adjacency(node: &XmlNode, element: &'static HpxmlElement) -> String {
    node.child(element)
        .map(|child| normalize_ascii(&child.text))
        .unwrap_or_default()
}

/// Read a length element that HPXML expresses in inches unless it carries a
/// `units` attribute.
fn parse_inch_length(node: Option<&XmlNode>) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else { return Ok(None) };
    if units_attr(node).is_some() {
        parse_value_with_units(Some(node), ValueKind::Length)
    } else {
        parse_value_with_units(Some(node), ValueKind::Raw).map(|value| value.map(length_in_to_m))
    }
}

/// Collect every `<FoundationWall>`'s validated geometry.
pub(super) fn collect_foundation_wall_geometries(
    details: &XmlNode,
) -> Result<Vec<FoundationWallGeometry>, HpxmlError> {
    let mut geometries = Vec::new();
    if let Some(group) = details.path(&[&ENCLOSURE, &FOUNDATION_WALLS]) {
        for wall in group.children_named(&FOUNDATION_WALL) {
            geometries.push(FoundationWallGeometry::parse(wall)?);
        }
    }
    Ok(geometries)
}

/// Resolve one slab's thermal spec from its `<Slab>` node and the building's
/// validated foundation wall geometries.
pub(super) fn resolve_slab_thermal_spec(
    slab_node: &XmlNode,
    interior_adjacent_to: &str,
    area_m2: f64,
    walls: &[FoundationWallGeometry],
) -> Result<SlabThermalSpec, HpxmlError> {
    let location = normalize_ascii(interior_adjacent_to);
    // `living space` is HPXML 3's spelling of the conditioned finished
    // space; it takes the same defaults as HPXML 4's `conditioned space`.
    let conditioned_finished = location == "conditioned space"
        || location == "living space"
        || location == "basement - conditioned";
    let crawlspace = location == "crawlspace - vented" || location == "crawlspace - unvented";

    let exposed_perimeter_m = match parse_value_with_units(
        slab_node
            .child(&EXPOSED_PERIMETER)
            .or_else(|| slab_node.child(&PERIMETER)),
        ValueKind::Length,
    )? {
        Some(perimeter) => perimeter,
        None => 4.0 * area_m2.sqrt(),
    };

    let thickness_m = parse_inch_length(slab_node.child(&THICKNESS))?.unwrap_or(if crawlspace {
        0.0
    } else {
        ISO13370_DEFAULT_SLAB_THICKNESS_M
    });

    let carpet_fraction = parse_value_with_units(
        slab_node.path(&[&EXTENSION, &CARPET_FRACTION]),
        ValueKind::Raw,
    )?
    .unwrap_or(if conditioned_finished {
        DEFAULT_CONDITIONED_CARPET_FRACTION
    } else {
        0.0
    });
    let carpet_r_m2_k_w = parse_value_with_units(
        slab_node.path(&[&EXTENSION, &CARPET_R_VALUE]),
        ValueKind::RValue,
    )?
    .unwrap_or(if conditioned_finished {
        DEFAULT_CONDITIONED_CARPET_R_M2_K_W
    } else {
        0.0
    });

    let perimeter_insulation_r_m2_k_w = parse_value_with_units(
        slab_node.path(&[&PERIMETER_INSULATION, &LAYER, &NOMINAL_R_VALUE]),
        ValueKind::RValue,
    )?
    .unwrap_or(0.0);
    let perimeter_insulation_depth_m = parse_value_with_units(
        slab_node.path(&[&PERIMETER_INSULATION, &LAYER, &INSULATION_DEPTH]),
        ValueKind::Length,
    )?
    .unwrap_or(0.0);

    let under_slab_insulation_r_m2_k_w = parse_value_with_units(
        slab_node.path(&[&UNDER_SLAB_INSULATION, &LAYER, &NOMINAL_R_VALUE]),
        ValueKind::RValue,
    )?
    .unwrap_or(0.0);
    let under_slab_insulation_width_m = parse_value_with_units(
        slab_node.path(&[&UNDER_SLAB_INSULATION, &LAYER, &INSULATION_WIDTH]),
        ValueKind::Length,
    )?
    .unwrap_or(0.0);
    let under_slab_insulation_spans_entire_slab = slab_node
        .path(&[
            &UNDER_SLAB_INSULATION,
            &LAYER,
            &INSULATION_SPANS_ENTIRE_SLAB,
        ])
        .map(|node| {
            xs_boolean(
                node,
                "UnderSlabInsulation/Layer/InsulationSpansEntireSlab",
                "Slab",
                &element_id(slab_node).unwrap_or_else(|| "unknown".to_string()),
            )
        })
        .transpose()?
        .unwrap_or(false);

    let exterior_horizontal_insulation_r_m2_k_w = parse_value_with_units(
        slab_node.path(&[&EXTERIOR_HORIZONTAL_INSULATION, &LAYER, &NOMINAL_R_VALUE]),
        ValueKind::RValue,
    )?
    .unwrap_or(0.0);
    let exterior_horizontal_insulation_width_m = parse_value_with_units(
        slab_node.path(&[&EXTERIOR_HORIZONTAL_INSULATION, &LAYER, &INSULATION_WIDTH]),
        ValueKind::Length,
    )?
    .unwrap_or(0.0);

    let declared_depth_m =
        parse_value_with_units(slab_node.child(&DEPTH_BELOW_GRADE), ValueKind::Length)?
            .unwrap_or(0.0);

    let (burial_depth_m, wall_thickness_m) =
        resolve_connected_wall_depth(&location, exposed_perimeter_m, declared_depth_m, walls);

    Ok(SlabThermalSpec {
        connected_space: (!location.is_empty()).then(|| location.to_string()),
        burial_depth_m,
        exposed_perimeter_m,
        thickness_m,
        carpet_fraction,
        carpet_r_m2_k_w,
        perimeter_insulation_r_m2_k_w,
        perimeter_insulation_depth_m,
        under_slab_insulation_r_m2_k_w,
        under_slab_insulation_width_m,
        under_slab_insulation_spans_entire_slab,
        exterior_horizontal_insulation_r_m2_k_w,
        exterior_horizontal_insulation_width_m,
        wall_thickness_m,
    })
}

/// Resolve the burial depth and effective wall thickness from the
/// ground-coupled foundation walls that share the slab's space.
///
/// `L_i = gross_area_i / height_i` is each connected wall's exposed length;
/// the walkout remainder `max(P_exp - sum(L_i), 0)` is carried at zero depth.
/// With no connected ground-coupled wall, the slab's own declared depth and
/// the no-wall thickness default are used.
fn resolve_connected_wall_depth(
    location: &str,
    exposed_perimeter_m: f64,
    declared_depth_m: f64,
    walls: &[FoundationWallGeometry],
) -> (f64, f64) {
    let ground_coupled: Vec<&FoundationWallGeometry> = walls
        .iter()
        .filter(|wall| {
            (wall.exterior_adjacent_to == location || wall.interior_adjacent_to == location)
                && wall.exterior_adjacent_to == "ground"
                && wall.gross_area_m2 > 0.0
                && wall.effective_height_m > 0.0
        })
        .collect();

    let lengths: Vec<f64> = ground_coupled
        .iter()
        .map(|wall| wall.gross_area_m2 / wall.effective_height_m)
        .collect();
    let total_length: f64 = lengths.iter().sum();
    if total_length <= 0.0 {
        return (declared_depth_m, ISO13370_DEFAULT_WALL_THICKNESS_M);
    }

    let exposed_fraction = (exposed_perimeter_m / total_length).min(1.0);
    let weights: Vec<f64> = lengths
        .iter()
        .map(|length| length * exposed_fraction)
        .collect();
    let walkout_length = (exposed_perimeter_m - total_length).max(0.0);
    let denominator: f64 = weights.iter().sum::<f64>() + walkout_length;
    if !denominator.is_finite() || denominator <= 0.0 {
        return (declared_depth_m, ISO13370_DEFAULT_WALL_THICKNESS_M);
    }

    let depth = ground_coupled
        .iter()
        .zip(&weights)
        .map(|(wall, weight)| weight * wall.depth_below_grade_m)
        .sum::<f64>()
        / denominator;
    let thickness = ground_coupled
        .iter()
        .zip(&weights)
        .map(|(wall, weight)| weight * wall.thickness_m)
        .sum::<f64>()
        / denominator;
    (depth, thickness)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;

    fn node(xml: &str) -> XmlNode {
        parse_xml_document(xml).expect("the test document must parse")
    }

    fn wall(xml: &str) -> FoundationWallGeometry {
        FoundationWallGeometry::parse(&node(xml)).expect("the test wall must parse")
    }

    fn basement_wall(
        id: &str,
        area_ft2: f64,
        height_ft: f64,
        depth_ft: f64,
        thickness_in: Option<f64>,
    ) -> String {
        let thickness = thickness_in
            .map(|value| format!("<Thickness>{value}</Thickness>"))
            .unwrap_or_default();
        format!(
            "<FoundationWall><SystemIdentifier id='{id}'/>\
             <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
             <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
             <Area units='ft2'>{area_ft2}</Area>\
             <Height units='ft'>{height_ft}</Height>\
             <DepthBelowGrade units='ft'>{depth_ft}</DepthBelowGrade>\
             {thickness}</FoundationWall>"
        )
    }

    fn basement_slab(area_ft2: f64, perimeter_ft: f64) -> XmlNode {
        node(&format!(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
             <Area units='ft2'>{area_ft2}</Area>\
             <ExposedPerimeter>{perimeter_ft}</ExposedPerimeter></Slab>"
        ))
    }

    /// A connected ground-coupled wall sets the slab's depth and thickness:
    /// `L = Area / Height = 150 ft`, the 110 ft exposed perimeter selects the
    /// whole wall, and the 7 ft depth and 8 in. thickness carry through.
    #[test]
    fn connected_wall_sets_the_length_weighted_depth_and_thickness() {
        let spec = resolve_slab_thermal_spec(
            &basement_slab(950.0, 110.0),
            "basement - conditioned",
            950.0 * 0.092_903_04,
            &[wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(8.0)))],
        )
        .expect("the slab spec must resolve");
        assert!((spec.burial_depth_m - 7.0 * 0.3048).abs() < 1e-9);
        assert!((spec.wall_thickness_m - 0.2032).abs() < 1e-9);
        assert!((spec.exposed_perimeter_m - 110.0 * 0.3048).abs() < 1e-9);
    }

    /// Multiple connected walls share the exposed perimeter in proportion to
    /// their gross lengths. A missing wall thickness takes the 8 in. default,
    /// and the walls' depths override the slab's own declared depth.
    #[test]
    fn connected_walls_weight_depth_and_thickness_by_gross_length() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
             <Area units='ft2'>950</Area>\
             <ExposedPerimeter>120</ExposedPerimeter>\
             <DepthBelowGrade>1</DepthBelowGrade></Slab>",
        );
        let first = wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(10.0)));
        let second_xml = basement_wall("W2", 400.0, 8.0, 3.0, None);
        assert!(
            !second_xml.contains("<Thickness>"),
            "W2 must omit <Thickness> to exercise the connected-wall thickness default"
        );
        let second = wall(&second_xml);
        assert_eq!(second.thickness_m, ISO13370_CONNECTED_WALL_THICKNESS_M);
        let spec = resolve_slab_thermal_spec(
            &slab,
            "basement - conditioned",
            950.0 * 0.092_903_04,
            &[first, second],
        )
        .expect("the slab spec must resolve");

        // Lengths are 150 ft and 50 ft, so the 120 ft perimeter apportions
        // 90 ft to W1 (10 in.) and 30 ft to W2 (default 8 in.).
        let expected_thickness_m =
            (90.0 * length_in_to_m(10.0) + 30.0 * ISO13370_CONNECTED_WALL_THICKNESS_M) / 120.0;
        assert!((spec.burial_depth_m - 6.0 * 0.3048).abs() < 1e-9);
        assert!((spec.wall_thickness_m - expected_thickness_m).abs() < 1e-9);
        assert!((spec.wall_thickness_m - 9.5 * 0.0254).abs() < 1e-9);
    }

    /// When the exposed perimeter exceeds the connected wall length the
    /// walkout remainder is carried at zero depth, diluting both the mean
    /// depth and the mean wall thickness.
    #[test]
    fn walkout_remainder_dilutes_depth_and_thickness() {
        let spec = resolve_slab_thermal_spec(
            &basement_slab(950.0, 200.0),
            "basement - conditioned",
            950.0 * 0.092_903_04,
            &[wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(8.0)))],
        )
        .expect("the slab spec must resolve");
        // z = 150/200 * 7 ft = 5.25 ft; t = 150/200 * 8 in.
        assert!((spec.burial_depth_m - 5.25 * 0.3048).abs() < 1e-9);
        assert!((spec.wall_thickness_m - 0.1524).abs() < 1e-9);
    }

    /// A slab whose space names no connected ground-coupled wall keeps its own
    /// declared `<DepthBelowGrade>` (or 0.0) and takes the no-wall thickness
    /// default, so a garage slab never inherits a basement wall.
    #[test]
    fn slab_without_a_connected_wall_keeps_its_declared_depth() {
        let walls = [wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(8.0)))];
        let garage_slab = node(
            "<Slab><SystemIdentifier id='Slab2'/>\
             <InteriorAdjacentTo>garage</InteriorAdjacentTo>\
             <Area units='ft2'>400</Area>\
             <ExposedPerimeter>40</ExposedPerimeter>\
             <DepthBelowGrade>0</DepthBelowGrade></Slab>",
        );
        let spec = resolve_slab_thermal_spec(&garage_slab, "garage", 400.0 * 0.092_903_04, &walls)
            .expect("the slab spec must resolve");
        assert_eq!(spec.burial_depth_m, 0.0);
        assert_eq!(spec.wall_thickness_m, ISO13370_DEFAULT_WALL_THICKNESS_M);
        assert_eq!(spec.carpet_fraction, 0.0);
        assert_eq!(spec.carpet_r_m2_k_w, 0.0);
    }

    /// With no connected wall, a nonzero declared slab depth is preserved
    /// rather than collapsing to the slab-on-grade default.
    #[test]
    fn slab_without_a_connected_wall_keeps_a_nonzero_declared_depth() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>garage</InteriorAdjacentTo>\
             <Area units='ft2'>400</Area>\
             <DepthBelowGrade>2.5</DepthBelowGrade></Slab>",
        );
        let spec = resolve_slab_thermal_spec(&slab, "garage", 400.0 * 0.092_903_04, &[])
            .expect("the slab spec must resolve");
        assert!((spec.burial_depth_m - 2.5 * 0.3048).abs() < 1e-12);
        assert_eq!(spec.wall_thickness_m, ISO13370_DEFAULT_WALL_THICKNESS_M);
    }

    /// A slab without a declared perimeter derives `4 * sqrt(area)`, and a
    /// conditioned finished slab takes the OS-HPXML concrete, carpet and
    /// carpet-fraction defaults.
    #[test]
    fn conditioned_finished_slab_defaults_perimeter_thickness_and_carpet() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
             <Area units='ft2'>100</Area></Slab>",
        );
        let area_m2 = 100.0 * 0.092_903_04;
        let spec = resolve_slab_thermal_spec(&slab, "basement - conditioned", area_m2, &[])
            .expect("the slab spec must resolve");
        assert!((spec.exposed_perimeter_m - 4.0 * area_m2.sqrt()).abs() < 1e-9);
        assert!((spec.thickness_m - 0.1016).abs() < 1e-9);
        assert!((spec.carpet_fraction - 0.8).abs() < 1e-9);
        assert!((spec.carpet_r_m2_k_w - 0.352_220).abs() < 1e-9);
    }

    /// HPXML 3's `living space` label is the same conditioned finished space
    /// as HPXML 4's `conditioned space`, so it takes the same carpet defaults.
    #[test]
    fn living_space_slab_uses_conditioned_finished_carpet_defaults() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
             <Area units='ft2'>100</Area></Slab>",
        );
        let spec = resolve_slab_thermal_spec(&slab, "living space", 100.0 * 0.092_903_04, &[])
            .expect("the living-space slab spec must resolve");
        assert_eq!(spec.thickness_m, 0.1016);
        assert_eq!(spec.carpet_fraction, 0.8);
        assert_eq!(spec.carpet_r_m2_k_w, 0.352_220);
    }

    /// A vented or unvented crawlspace floor defaults to dirt: zero thickness
    /// and no carpet.
    #[test]
    fn crawlspace_slab_defaults_to_dirt() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>crawlspace - vented</InteriorAdjacentTo>\
             <Area units='ft2'>100</Area></Slab>",
        );
        let spec =
            resolve_slab_thermal_spec(&slab, "crawlspace - vented", 100.0 * 0.092_903_04, &[])
                .expect("the slab spec must resolve");
        assert_eq!(spec.thickness_m, 0.0);
        assert_eq!(spec.carpet_fraction, 0.0);
        assert_eq!(spec.carpet_r_m2_k_w, 0.0);
    }

    /// Explicit thickness, carpet, perimeter, under-slab and exterior
    /// horizontal insulation parse to SI.
    #[test]
    fn explicit_slab_thermal_elements_parse_to_si() {
        let slab = node(
            "<Slab><SystemIdentifier id='Slab1'/>\
             <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
             <Area units='ft2'>100</Area>\
             <Thickness>6</Thickness>\
             <PerimeterInsulation><Layer><NominalRValue>10</NominalRValue>\
             <InsulationDepth units='ft'>4</InsulationDepth></Layer></PerimeterInsulation>\
             <UnderSlabInsulation><Layer><NominalRValue>5</NominalRValue>\
             <InsulationSpansEntireSlab>true</InsulationSpansEntireSlab></Layer></UnderSlabInsulation>\
             <ExteriorHorizontalInsulation><Layer><NominalRValue>7.5</NominalRValue>\
             <InsulationWidth units='ft'>2</InsulationWidth></Layer></ExteriorHorizontalInsulation>\
             <extension><CarpetFraction>0.25</CarpetFraction>\
             <CarpetRValue>4</CarpetRValue></extension></Slab>",
        );
        let spec =
            resolve_slab_thermal_spec(&slab, "basement - conditioned", 100.0 * 0.092_903_04, &[])
                .expect("the slab spec must resolve");
        let r_ip_to_si = hares_physics::units::r_value_ip_to_si;
        assert!((spec.thickness_m - 6.0 * 0.0254).abs() < 1e-9);
        assert!((spec.perimeter_insulation_r_m2_k_w - r_ip_to_si(10.0)).abs() < 1e-9);
        assert!((spec.perimeter_insulation_depth_m - 4.0 * 0.3048).abs() < 1e-9);
        assert!((spec.under_slab_insulation_r_m2_k_w - r_ip_to_si(5.0)).abs() < 1e-9);
        assert!(spec.under_slab_insulation_spans_entire_slab);
        assert!((spec.exterior_horizontal_insulation_r_m2_k_w - r_ip_to_si(7.5)).abs() < 1e-9);
        assert!((spec.exterior_horizontal_insulation_width_m - 2.0 * 0.3048).abs() < 1e-9);
        assert!((spec.carpet_fraction - 0.25).abs() < 1e-9);
        assert!((spec.carpet_r_m2_k_w - r_ip_to_si(4.0)).abs() < 1e-9);
    }

    /// A missing `<Height>` uses one foot, not one metre.
    #[test]
    fn missing_height_defaults_to_one_foot() {
        let geometry = wall(
            "<FoundationWall><SystemIdentifier id='W1'/>\
             <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
             <Area units='ft2'>60</Area></FoundationWall>",
        );
        assert!((geometry.effective_height_m - 0.3048).abs() < 1e-12);
        assert!((geometry.depth_below_grade_m - 0.3048).abs() < 1e-12);
    }

    /// A zero-height wall is not a walkout: its geometry is invalid even
    /// when the burial depth is also zero.
    #[test]
    fn zero_height_fails_closed() {
        let err = FoundationWallGeometry::parse(&node(
            "<FoundationWall><SystemIdentifier id='W1'/>\
             <Area units='ft2'>60</Area><Height units='ft'>0</Height>\
             <DepthBelowGrade units='ft'>0</DepthBelowGrade></FoundationWall>",
        ))
        .expect_err("a zero-height wall must fail");
        let shown = err.to_string();
        assert!(shown.contains("W1"), "the error names the wall: {shown}");
        assert!(
            shown.contains("Height"),
            "the error names the height: {shown}"
        );
    }

    /// A negative burial depth fails closed naming the wall.
    #[test]
    fn negative_burial_depth_fails_closed() {
        let err = FoundationWallGeometry::parse(&node(
            "<FoundationWall><SystemIdentifier id='W1'/>\
             <Area units='ft2'>60</Area>\
             <Height units='ft'>8</Height>\
             <DepthBelowGrade units='ft'>-1</DepthBelowGrade></FoundationWall>",
        ))
        .expect_err("a negative depth must fail");
        let shown = err.to_string();
        assert!(shown.contains("W1"), "the error names the wall: {shown}");
        assert!(shown.contains("DepthBelowGrade"), "{shown}");
    }

    /// A burial depth above the wall height fails closed naming the wall.
    #[test]
    fn depth_above_height_fails_closed() {
        let err = FoundationWallGeometry::parse(&node(
            "<FoundationWall><SystemIdentifier id='W2'/>\
             <Area units='ft2'>60</Area>\
             <Height units='ft'>8</Height>\
             <DepthBelowGrade units='ft'>10</DepthBelowGrade></FoundationWall>",
        ))
        .expect_err("a depth above the height must fail");
        let shown = err.to_string();
        assert!(shown.contains("W2"), "the error names the wall: {shown}");
    }

    /// A zero declared exposed perimeter cannot select any wall length: the
    /// weighting falls back to the declared depth with a finite thickness
    /// rather than dividing by zero.
    #[test]
    fn zero_exposed_perimeter_with_a_connected_wall_stays_finite() {
        let spec = resolve_slab_thermal_spec(
            &basement_slab(950.0, 0.0),
            "basement - conditioned",
            950.0 * 0.092_903_04,
            &[wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(8.0)))],
        )
        .expect("the slab spec must resolve");
        assert!(spec.burial_depth_m.is_finite());
        assert!(spec.wall_thickness_m.is_finite());
    }

    /// The connected-wall match uses the raw space label, not the merged zone
    /// type: a basement wall is not connected to a garage slab.
    #[test]
    fn a_basement_wall_is_not_connected_to_a_garage_slab() {
        let walls = [wall(&basement_wall("W1", 1200.0, 8.0, 7.0, Some(8.0)))];
        let garage_slab = node(
            "<Slab><SystemIdentifier id='Slab2'/>\
             <InteriorAdjacentTo>garage</InteriorAdjacentTo>\
             <Area units='ft2'>400</Area>\
             <ExposedPerimeter>40</ExposedPerimeter></Slab>",
        );
        let spec = resolve_slab_thermal_spec(&garage_slab, "garage", 400.0 * 0.092_903_04, &walls)
            .expect("the slab spec must resolve");
        assert_eq!(spec.burial_depth_m, 0.0);
    }
}
