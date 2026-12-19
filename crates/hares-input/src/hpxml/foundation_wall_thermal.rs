//! HPXML foundation wall thermal specification parsing.
//!
//! One `<FoundationWall>` resolves to a pure-SI [`FoundationWallThermalSpec`]
//! for a chosen strip (the below-grade portion or the above-grade sibling).
//! The spec carries the OpenStudio-HPXML v1.12.0 foundation wall material
//! properties, the interior finish, and the exterior/interior insulation
//! layers intersected with the strip, so the envelope conversion never routes
//! a ground-coupled wall through the legacy `Soil-12in` / `*FicR`
//! construction-table placeholders.
//!
//! A declared `<AssemblyEffectiveRValue>` includes the HPXML interior wall
//! film, the structural wall, the interior finish, and the insulation. The
//! parser strips the film, the structure, and the finish and places the
//! remainder as full-height exterior rigid insulation, matching
//! OpenStudio-HPXML `constructions.rb` `apply_foundation_wall`.

use hares_physics::ground::HPXML_INTERIOR_WALL_FILM_R_M2_K_W;
use hares_physics::units as conv;
use hares_types::normalize_ascii;

use super::HpxmlError;
use super::building::{ValueKind, XmlNode, parse_value_with_units, units_attr};
use super::elements::*;
use super::xml_helpers::element_id;

/// The HPXML default foundation wall thickness: 8 in.
const DEFAULT_THICKNESS_M: f64 = 0.2032;

/// The HPXML default foundation wall height when `<Height>` is absent: one
/// foot, HPXML's length unit for the element.
const DEFAULT_HEIGHT_M: f64 = 0.3048;

/// The HPXML default interior finish thickness: 0.5 in.
const DEFAULT_INTERIOR_FINISH_THICKNESS_M: f64 = 0.0127;

/// The rigid insulation thermal properties OpenStudio-HPXML assigns to
/// foundation wall insulation (`BaseMaterial.InsulationRigid`), in SI.
#[derive(Debug, Clone, Copy, PartialEq)]
struct InsulationThermalProps {
    /// Thermal conductivity [W/(m*K)].
    conductivity_w_m_k: f64,
    /// Density [kg/m^3].
    density_kg_m3: f64,
    /// Specific heat [J/(kg*K)].
    specific_heat_j_kg_k: f64,
}

/// The rigid insulation properties OpenStudio-HPXML assigns to foundation
/// wall insulation (`BaseMaterial.InsulationRigid`), in SI.
fn rigid_insulation_properties() -> InsulationThermalProps {
    InsulationThermalProps {
        conductivity_w_m_k: conv::conductivity_btu_in_h_ft2_f_to_w_m_k(0.204),
        density_kg_m3: conv::density_lb_ft3_to_kg_m3(2.0),
        specific_heat_j_kg_k: conv::specific_heat_btu_lb_f_to_j_kg_k(0.29),
    }
}

/// The HPXML `<FoundationWall><Type>` structure.
///
/// The eight variants are the OpenStudio-HPXML `FoundationWallMaterial`
/// structures (`materials.rb`), each with its SI conductivity, density, and
/// specific heat. `Wood` is an open cavity wall modeled as 0.5 in. of
/// sheathing, matching OpenStudio-HPXML, so its thickness is independent of
/// the declared `<Thickness>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundationWallType {
    /// Poured solid concrete.
    SolidConcrete,
    /// Two wythes of brick.
    DoubleBrick,
    /// An open wood cavity wall modeled as 0.5 in. of sheathing.
    Wood,
    /// Concrete block with solid grout cores.
    ConcreteBlockSolidCore,
    /// Hollow concrete block.
    ConcreteBlock,
    /// Concrete block with perlite cores.
    ConcreteBlockPerliteCore,
    /// Concrete block with foam cores.
    ConcreteBlockFoamCore,
    /// Concrete block with vermiculite cores.
    ConcreteBlockVermiculiteCore,
}

impl FoundationWallType {
    /// Parse the normalized HPXML `<Type>` text, defaulting an absent type to
    /// solid concrete (OpenStudio-HPXML `defaults.rb`).
    fn parse(text: Option<&str>) -> Result<Self, HpxmlError> {
        let Some(text) = text else {
            return Ok(Self::SolidConcrete);
        };
        match text {
            "" | "solid concrete" => Ok(Self::SolidConcrete),
            "double brick" => Ok(Self::DoubleBrick),
            "wood" => Ok(Self::Wood),
            "concrete block solid core" => Ok(Self::ConcreteBlockSolidCore),
            "concrete block" => Ok(Self::ConcreteBlock),
            "concrete block perlite core" => Ok(Self::ConcreteBlockPerliteCore),
            "concrete block foam core" => Ok(Self::ConcreteBlockFoamCore),
            "concrete block vermiculite core" => Ok(Self::ConcreteBlockVermiculiteCore),
            other => Err(HpxmlError::Parse(
                format!(
                    "FoundationWall/Type '{other}' is not one of the OpenStudio-HPXML foundation \
                     wall structures (solid concrete, double brick, wood, concrete block, concrete \
                     block solid core, concrete block perlite core, concrete block foam core, \
                     concrete block vermiculite core)"
                )
                .into(),
            )),
        }
    }

    /// The structure's SI material properties at the declared thickness,
    /// applying the fixed thickness override OpenStudio-HPXML gives `Wood`.
    fn structure(self, declared_thickness_m: f64) -> FoundationWallStructure {
        let (k_in, rho_lb_ft3, cp_btu_lb_f, thickness_override_in) = match self {
            Self::SolidConcrete => (12.5, 140.0, 0.2, None),
            Self::DoubleBrick => (5.5, 110.0, 0.19, None),
            Self::Wood => (0.8004, 32.0, 0.29, Some(0.5)),
            Self::ConcreteBlockSolidCore => (8.5, 115.0, 0.2, None),
            Self::ConcreteBlock => (5.0, 45.0, 0.2, None),
            Self::ConcreteBlockPerliteCore => (2.0, 67.0, 0.2, None),
            Self::ConcreteBlockFoamCore => (1.8, 67.0, 0.2, None),
            Self::ConcreteBlockVermiculiteCore => (2.1, 67.0, 0.2, None),
        };
        FoundationWallStructure {
            conductivity_w_m_k: conv::conductivity_btu_in_h_ft2_f_to_w_m_k(k_in),
            density_kg_m3: conv::density_lb_ft3_to_kg_m3(rho_lb_ft3),
            specific_heat_j_kg_k: conv::specific_heat_btu_lb_f_to_j_kg_k(cp_btu_lb_f),
            thickness_m: thickness_override_in
                .map(conv::length_in_to_m)
                .unwrap_or(declared_thickness_m),
        }
    }
}

/// One structural foundation wall's SI material properties and thickness.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FoundationWallStructure {
    conductivity_w_m_k: f64,
    density_kg_m3: f64,
    specific_heat_j_kg_k: f64,
    thickness_m: f64,
}

/// The interior finish OpenStudio-HPXML applies to a foundation wall.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallInteriorFinish {
    /// Finish conductivity [W/(m*K)].
    pub conductivity_w_m_k: f64,
    /// Finish density [kg/m^3].
    pub density_kg_m3: f64,
    /// Finish specific heat [J/(kg*K)].
    pub specific_heat_j_kg_k: f64,
    /// Finish thickness `[m]`.
    pub thickness_m: f64,
}

impl FoundationWallInteriorFinish {
    /// The finish's areal resistance [m^2*K/W].
    fn resistance_m2_k_w(self) -> f64 {
        self.thickness_m / self.conductivity_w_m_k
    }

    /// The finish's areal capacitance [kJ/(m^2*K)].
    fn capacitance_kj_m2_k(self) -> f64 {
        self.density_kg_m3 * self.specific_heat_j_kg_k * self.thickness_m / 1000.0
    }
}

/// Which vertical strip of a foundation wall a spec describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundationWallStrip {
    /// The portion of the wall below the ground surface.
    BelowGrade,
    /// The portion of the wall exposed to outdoor air.
    AboveGrade,
}

/// Where an insulation layer sits relative to the structural wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsulationPlacement {
    Exterior,
    Interior,
}

/// One declared foundation wall insulation layer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FoundationWallInsulationLayer {
    /// Rated resistance [m^2*K/W].
    resistance_m2_k_w: f64,
    /// Distance from the wall top to the layer's top `[m]`.
    top_m: f64,
    /// Distance from the wall top to the layer's bottom `[m]`.
    bottom_m: f64,
    /// Whether the layer sits outside or inside the structural wall.
    placement: InsulationPlacement,
}

/// The declared foundation wall insulation: an assembly R-value or explicit
/// layers.
#[derive(Debug, Clone, PartialEq)]
enum FoundationWallInsulation {
    /// `<AssemblyEffectiveRValue>`, which includes the interior film.
    AssemblyEffective { r_m2_k_w: f64 },
    /// One or more `<Insulation><Layer>` declarations.
    Layers(Vec<FoundationWallInsulationLayer>),
}

/// One exterior-to-interior material layer of a strip's build-up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallLayer {
    /// Layer resistance [m^2*K/W].
    pub resistance_m2_k_w: f64,
    /// Layer areal capacitance [kJ/(m^2*K)].
    pub capacitance_kj_m2_k: f64,
}

/// The pure-SI thermal description of one foundation wall strip.
///
/// `layers` run exterior to interior and exclude surface films and the ISO
/// soil resistance, which the envelope conversion adds.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundationWallThermalSpec {
    /// Normalized HPXML space that connects this wall to its slab. `None` for
    /// a programmatic spec, whose consumer falls back to its zone.
    pub connected_space: Option<String>,
    /// Source foundation wall's burial depth below grade `[m]`. Carried on
    /// both strips; below-grade ground coupling and above-grade centroid
    /// geometry read it.
    pub depth_below_grade_m: f64,
    /// Source foundation wall's total height `[m]` from its top to its base.
    /// Carried on both strips; an above-grade strip's exposed height is
    /// `height_m - depth_below_grade_m`.
    pub height_m: f64,
    /// Exterior-to-interior material layers of the strip.
    pub layers: Vec<FoundationWallLayer>,
}

impl FoundationWallThermalSpec {
    /// Wall build-up resistance excluding films and soil [m^2*K/W].
    #[must_use]
    pub fn r_wall_m2_k_w(&self) -> f64 {
        self.layers
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum()
    }
}

/// Parse the normalized `<Type>` of a wall node.
fn parse_wall_type(node: &XmlNode) -> Result<FoundationWallType, HpxmlError> {
    let text = node
        .child(&TYPE)
        .map(|type_node| normalize_ascii(&type_node.text))
        .unwrap_or_default();
    FoundationWallType::parse(Some(&text))
}

/// Parse the interior finish, if any.
///
/// `<Type>none</Type>` and a zero thickness yield no finish. Gypsum board,
/// gypsum composite board, and plaster take the OpenStudio-HPXML gypsum
/// properties; wood takes the wood properties. A missing type is gypsum
/// board.
fn parse_interior_finish(
    node: &XmlNode,
    id: &str,
) -> Result<Option<FoundationWallInteriorFinish>, HpxmlError> {
    let Some(finish) = node.child(&INTERIOR_FINISH) else {
        return Ok(None);
    };
    let finish_type = finish
        .child(&TYPE)
        .map(|type_node| normalize_ascii(&type_node.text))
        .unwrap_or_else(|| "gypsum board".to_string());
    let thickness_m =
        parse_inch_length(finish.child(&THICKNESS))?.unwrap_or(DEFAULT_INTERIOR_FINISH_THICKNESS_M);
    if !thickness_m.is_finite() || thickness_m < 0.0 {
        return Err(HpxmlError::InvalidField {
            path: "FoundationWall/InteriorFinish/Thickness",
            system_kind: "FoundationWall",
            system_id: id.to_string(),
            value_received: thickness_m.to_string(),
            reason: "the interior finish thickness must be non-negative".into(),
        });
    }
    if thickness_m == 0.0 || finish_type == "none" {
        return Ok(None);
    }
    let (conductivity_w_m_k, density_kg_m3, specific_heat_j_kg_k) = match finish_type.as_str() {
        "gypsum board" | "gypsum composite board" | "plaster" => (
            conv::conductivity_btu_in_h_ft2_f_to_w_m_k(1.1112),
            conv::density_lb_ft3_to_kg_m3(50.0),
            conv::specific_heat_btu_lb_f_to_j_kg_k(0.2),
        ),
        "wood" => (
            conv::conductivity_btu_in_h_ft2_f_to_w_m_k(0.8004),
            conv::density_lb_ft3_to_kg_m3(32.0),
            conv::specific_heat_btu_lb_f_to_j_kg_k(0.29),
        ),
        other => {
            return Err(HpxmlError::InvalidField {
                path: "FoundationWall/InteriorFinish/Type",
                system_kind: "FoundationWall",
                system_id: id.to_string(),
                value_received: other.to_string(),
                reason: "the interior finish must be gypsum board, gypsum composite board, \
                         plaster, wood, or none"
                    .into(),
            });
        }
    };
    Ok(Some(FoundationWallInteriorFinish {
        conductivity_w_m_k,
        density_kg_m3,
        specific_heat_j_kg_k,
        thickness_m,
    }))
}

/// Read a length element HPXML expresses in inches unless it carries a
/// `units` attribute.
fn parse_inch_length(node: Option<&XmlNode>) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else { return Ok(None) };
    if units_attr(node).is_some() {
        parse_value_with_units(Some(node), ValueKind::Length)
    } else {
        parse_value_with_units(Some(node), ValueKind::Raw)
            .map(|value| value.map(conv::length_in_to_m))
    }
}

/// Parse the wall's declared insulation.
fn parse_insulation(
    node: &XmlNode,
    id: &str,
    height_m: f64,
) -> Result<FoundationWallInsulation, HpxmlError> {
    if let Some(assembly_r) = parse_value_with_units(
        node.first_descendant(&ASSEMBLY_EFFECTIVE_R_VALUE),
        ValueKind::RValue,
    )? {
        return Ok(FoundationWallInsulation::AssemblyEffective {
            r_m2_k_w: assembly_r,
        });
    }
    let mut layers = Vec::new();
    if let Some(insulation) = node.child(&INSULATION) {
        let mut nodes = Vec::new();
        insulation.descendants(&LAYER, &mut nodes);
        for layer in nodes {
            let resistance_m2_k_w =
                parse_value_with_units(layer.child(&NOMINAL_R_VALUE), ValueKind::RValue)?
                    .unwrap_or(0.0);
            let placement = match layer
                .child(&INSTALLATION_TYPE)
                .map(|installation| normalize_ascii(&installation.text))
                .unwrap_or_default()
                .as_str()
            {
                "continuous - exterior" | "exterior" => InsulationPlacement::Exterior,
                "continuous - interior" | "interior" | "" => InsulationPlacement::Interior,
                other => {
                    return Err(HpxmlError::InvalidField {
                        path: "FoundationWall/Insulation/Layer/InstallationType",
                        system_kind: "FoundationWall",
                        system_id: id.to_string(),
                        value_received: other.to_string(),
                        reason: "the installation type must be continuous - exterior or \
                                 continuous - interior"
                            .into(),
                    });
                }
            };
            let top_m = parse_value_with_units(
                layer.child(&DISTANCE_TO_TOP_OF_INSULATION),
                ValueKind::Length,
            )?
            .unwrap_or(0.0);
            let bottom_m = parse_value_with_units(
                layer.child(&DISTANCE_TO_BOTTOM_OF_INSULATION),
                ValueKind::Length,
            )?
            .unwrap_or(height_m);
            validate_interval(id, top_m, bottom_m, height_m)?;
            if resistance_m2_k_w == 0.0 {
                continue;
            }
            if resistance_m2_k_w < 0.0 {
                return Err(HpxmlError::InvalidField {
                    path: "FoundationWall/Insulation/Layer/NominalRValue",
                    system_kind: "FoundationWall",
                    system_id: id.to_string(),
                    value_received: resistance_m2_k_w.to_string(),
                    reason: "the insulation resistance must be non-negative".into(),
                });
            }
            layers.push(FoundationWallInsulationLayer {
                resistance_m2_k_w,
                top_m,
                bottom_m,
                placement,
            });
        }
    }
    Ok(FoundationWallInsulation::Layers(layers))
}

/// Fail closed on an insulation interval outside the wall.
fn validate_interval(id: &str, top_m: f64, bottom_m: f64, height_m: f64) -> Result<(), HpxmlError> {
    if top_m.is_finite()
        && bottom_m.is_finite()
        && top_m >= 0.0
        && bottom_m >= top_m
        && bottom_m <= height_m + 1e-9
    {
        return Ok(());
    }
    Err(HpxmlError::InvalidField {
        path: "FoundationWall/Insulation/Layer",
        system_kind: "FoundationWall",
        system_id: id.to_string(),
        value_received: format!("top {top_m} m, bottom {bottom_m} m"),
        reason: format!("the insulation interval must lie within [0, Height = {height_m} m]")
            .into(),
    })
}

/// The strip's interval measured downward from the wall top.
fn strip_interval(
    strip: FoundationWallStrip,
    height_m: f64,
    depth_below_grade_m: f64,
) -> (f64, f64) {
    match strip {
        FoundationWallStrip::AboveGrade => (0.0, height_m - depth_below_grade_m),
        FoundationWallStrip::BelowGrade => (height_m - depth_below_grade_m, height_m),
    }
}

/// Resolve one foundation wall strip's SI thermal spec.
///
/// # Errors
///
/// Returns an error naming the wall when its type, interior finish,
/// insulation interval, or assembly R-value is not representable.
pub(super) fn resolve_foundation_wall_spec(
    node: &XmlNode,
    strip: FoundationWallStrip,
) -> Result<FoundationWallThermalSpec, HpxmlError> {
    let id = element_id(node).unwrap_or_else(|| "unknown".to_string());
    let wall_type = parse_wall_type(node)?;
    let height_m =
        parse_value_with_units(node.child(&HEIGHT), ValueKind::Length)?.unwrap_or(DEFAULT_HEIGHT_M);
    let depth_below_grade_m =
        parse_value_with_units(node.child(&DEPTH_BELOW_GRADE), ValueKind::Length)?
            .unwrap_or(height_m);
    let declared_thickness_m =
        parse_inch_length(node.child(&THICKNESS))?.unwrap_or(DEFAULT_THICKNESS_M);
    if !declared_thickness_m.is_finite() || declared_thickness_m <= 0.0 {
        return Err(HpxmlError::InvalidField {
            path: "FoundationWall/Thickness",
            system_kind: "FoundationWall",
            system_id: id,
            value_received: declared_thickness_m.to_string(),
            reason: "the structural wall thickness must be positive".into(),
        });
    }
    let structure = wall_type.structure(declared_thickness_m);
    let interior_finish = parse_interior_finish(node, &id)?;
    let insulation = parse_insulation(node, &id, height_m)?;
    let mut spec = build_spec(
        strip,
        height_m,
        depth_below_grade_m,
        structure,
        interior_finish,
        insulation,
        &id,
    )?;
    spec.connected_space = node
        .child(&INTERIOR_ADJACENT_TO)
        .map(|child| normalize_ascii(&child.text))
        .filter(|space| !space.is_empty());
    Ok(spec)
}

/// Assemble the strip's layer stack from the parsed properties.
fn build_spec(
    strip: FoundationWallStrip,
    height_m: f64,
    depth_below_grade_m: f64,
    structure: FoundationWallStructure,
    interior_finish: Option<FoundationWallInteriorFinish>,
    insulation: FoundationWallInsulation,
    id: &str,
) -> Result<FoundationWallThermalSpec, HpxmlError> {
    let structure_r = structure.thickness_m / structure.conductivity_w_m_k;
    let structure_c =
        structure.density_kg_m3 * structure.specific_heat_j_kg_k * structure.thickness_m / 1000.0;
    let mut finish_r = interior_finish.map_or(0.0, FoundationWallInteriorFinish::resistance_m2_k_w);
    let mut finish_c =
        interior_finish.map_or(0.0, FoundationWallInteriorFinish::capacitance_kj_m2_k);
    let r_base = structure_r + finish_r;

    let (strip_start, strip_end) = strip_interval(strip, height_m, depth_below_grade_m);
    let strip_length = strip_end - strip_start;
    let (exterior_r, exterior_c, interior_r, interior_c) = match insulation {
        FoundationWallInsulation::AssemblyEffective { r_m2_k_w } => {
            if r_m2_k_w <= HPXML_INTERIOR_WALL_FILM_R_M2_K_W {
                return Err(assembly_r_error(
                    id,
                    r_m2_k_w,
                    "the declared assembly R-value does not exceed the HPXML interior wall film \
                     resistance",
                ));
            }
            let mut r_ins = r_m2_k_w - HPXML_INTERIOR_WALL_FILM_R_M2_K_W - structure_r - finish_r;
            if r_ins < 0.0 {
                // Retry without the interior finish, as OpenStudio-HPXML does.
                finish_r = 0.0;
                finish_c = 0.0;
                r_ins = r_m2_k_w - HPXML_INTERIOR_WALL_FILM_R_M2_K_W - structure_r;
            }
            if r_ins < 0.0 {
                return Err(assembly_r_error(
                    id,
                    r_m2_k_w,
                    "the declared assembly R-value leaves no resistance after the HPXML interior \
                     film and the structural wall",
                ));
            }
            let props = rigid_insulation_properties();
            (
                r_ins,
                props.conductivity_w_m_k * props.density_kg_m3 * props.specific_heat_j_kg_k * r_ins
                    / 1000.0,
                0.0,
                0.0,
            )
        }
        FoundationWallInsulation::Layers(layers) => {
            resolve_layer_insulation(&layers, strip_start, strip_end, strip_length, r_base)
        }
    };

    let mut out = Vec::new();
    if exterior_r > 0.0 {
        out.push(FoundationWallLayer {
            resistance_m2_k_w: exterior_r,
            capacitance_kj_m2_k: exterior_c,
        });
    }
    out.push(FoundationWallLayer {
        resistance_m2_k_w: structure_r,
        capacitance_kj_m2_k: structure_c,
    });
    if interior_r > 0.0 {
        out.push(FoundationWallLayer {
            resistance_m2_k_w: interior_r,
            capacitance_kj_m2_k: interior_c,
        });
    }
    if finish_r > 0.0 {
        out.push(FoundationWallLayer {
            resistance_m2_k_w: finish_r,
            capacitance_kj_m2_k: finish_c,
        });
    }
    Ok(FoundationWallThermalSpec {
        connected_space: None,
        depth_below_grade_m,
        height_m,
        layers: out,
    })
}

/// The parallel-path effective resistance of a partially insulated strip and
/// the coverage-weighted capacitance of each side.
///
/// Each maximal band with the same active layers is one parallel path, so the
/// strip's effective transmittance is the coverage-weighted sum of each band's
/// reciprocal resistance. The added resistance is distributed to the exterior
/// and interior sides in proportion to their nominal resistances, preserving
/// the strip's series resistance.
fn resolve_layer_insulation(
    layers: &[FoundationWallInsulationLayer],
    strip_start: f64,
    strip_end: f64,
    strip_length: f64,
    r_base: f64,
) -> (f64, f64, f64, f64) {
    if strip_length <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let props = rigid_insulation_properties();
    let mut exterior_nominal = 0.0;
    let mut interior_nominal = 0.0;
    let mut exterior_c = 0.0;
    let mut interior_c = 0.0;
    let mut breakpoints = vec![strip_start, strip_end];
    for layer in layers {
        let overlap = (layer.bottom_m.min(strip_end) - layer.top_m.max(strip_start)).max(0.0);
        if overlap <= 0.0 {
            continue;
        }
        let coverage = (overlap / strip_length).min(1.0);
        let capacitance = props.conductivity_w_m_k
            * props.density_kg_m3
            * props.specific_heat_j_kg_k
            * layer.resistance_m2_k_w
            * coverage
            / 1000.0;
        match layer.placement {
            InsulationPlacement::Exterior => {
                exterior_nominal += layer.resistance_m2_k_w;
                exterior_c += capacitance;
            }
            InsulationPlacement::Interior => {
                interior_nominal += layer.resistance_m2_k_w;
                interior_c += capacitance;
            }
        }
        breakpoints.push(layer.top_m.max(strip_start));
        breakpoints.push(layer.bottom_m.min(strip_end));
    }
    breakpoints.sort_by(|a, b| a.total_cmp(b));
    breakpoints.dedup();
    let nominal = exterior_nominal + interior_nominal;
    if nominal <= 0.0 || r_base <= 0.0 {
        return (0.0, exterior_c, 0.0, interior_c);
    }

    // Each distinct band is one parallel path. A layer adds resistance only
    // to bands inside its own interval, including when exterior and interior
    // layers have different endpoints.
    let mut effective_u = 0.0;
    for interval in breakpoints.windows(2) {
        let (start, end) = (interval[0], interval[1]);
        if end <= start {
            continue;
        }
        let midpoint = (start + end) / 2.0;
        let mut band_r = r_base;
        for layer in layers {
            if layer.top_m <= midpoint && layer.bottom_m >= midpoint {
                band_r += layer.resistance_m2_k_w;
            }
        }
        effective_u += (end - start) / strip_length / band_r;
    }
    let r_effective = 1.0 / effective_u;
    let added = (r_effective - r_base).max(0.0);
    let exterior_r = added * exterior_nominal / nominal;
    let interior_r = added * interior_nominal / nominal;
    (exterior_r, exterior_c, interior_r, interior_c)
}

/// The fail-closed error for an unusable assembly R-value.
fn assembly_r_error(id: &str, r_m2_k_w: f64, reason: &str) -> HpxmlError {
    HpxmlError::InvalidField {
        path: "FoundationWall/Insulation/AssemblyEffectiveRValue",
        system_kind: "FoundationWall",
        system_id: id.to_string(),
        value_received: r_m2_k_w.to_string(),
        reason: reason.to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;

    fn node(xml: &str) -> XmlNode {
        parse_xml_document(xml).expect("the test document must parse")
    }

    fn wall(body: &str) -> XmlNode {
        node(&format!(
            "<FoundationWall><SystemIdentifier id='FW1'/>{body}</FoundationWall>"
        ))
    }

    /// The solid concrete structure uses the OpenStudio-HPXML conductivity and
    /// the declared 8 in. thickness, and the gypsum finish rides the interior.
    #[test]
    fn solid_concrete_with_gypsum_finish_builds_the_structure_and_finish() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Type>solid concrete</Type><Height>8.0</Height>\
                 <DepthBelowGrade>7.0</DepthBelowGrade><Thickness>8.0</Thickness>\
                 <InteriorFinish><Type>gypsum board</Type></InteriorFinish>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");
        let k = conv::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5);
        assert!((k - 1.802_848_875).abs() < 1e-9, "k = {k}");
        let structure = spec.layers[0];
        assert!((structure.resistance_m2_k_w - 0.2032 / k).abs() < 1e-12);
        assert_eq!(spec.layers.len(), 2, "structure plus finish");
        let finish = spec.layers[1];
        let finish_k = conv::conductivity_btu_in_h_ft2_f_to_w_m_k(1.1112);
        assert!((finish.resistance_m2_k_w - 0.0127 / finish_k).abs() < 1e-12);
        assert!(
            (spec.r_wall_m2_k_w() - (structure.resistance_m2_k_w + finish.resistance_m2_k_w)).abs()
                < 1e-12
        );
    }

    /// All eight HPXML structure types resolve with the OpenStudio-HPXML
    /// conductivity, density, and specific heat; wood keeps its fixed 0.5 in.
    /// sheathing thickness.
    #[test]
    fn every_hpxml_structure_type_resolves() {
        for (text, k_in, rho_lb_ft3, cp_btu_lb_f) in [
            ("solid concrete", 12.5, 140.0, 0.2),
            ("double brick", 5.5, 110.0, 0.19),
            ("wood", 0.8004, 32.0, 0.29),
            ("concrete block solid core", 8.5, 115.0, 0.2),
            ("concrete block", 5.0, 45.0, 0.2),
            ("concrete block perlite core", 2.0, 67.0, 0.2),
            ("concrete block foam core", 1.8, 67.0, 0.2),
            ("concrete block vermiculite core", 2.1, 67.0, 0.2),
        ] {
            let spec = resolve_foundation_wall_spec(
                &wall(&format!(
                    "<Type>{text}</Type><Height>8.0</Height>\
                     <DepthBelowGrade>7.0</DepthBelowGrade><Thickness>8.0</Thickness>"
                )),
                FoundationWallStrip::BelowGrade,
            )
            .unwrap_or_else(|err| panic!("{text} must resolve: {err}"));
            let thickness_m = if text == "wood" { 0.0127 } else { 0.2032 };
            let expected = thickness_m / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(k_in);
            assert!(
                (spec.layers[0].resistance_m2_k_w - expected).abs() < 1e-12,
                "{text}: {} vs {expected}",
                spec.layers[0].resistance_m2_k_w
            );
            let expected_c = conv::density_lb_ft3_to_kg_m3(rho_lb_ft3)
                * conv::specific_heat_btu_lb_f_to_j_kg_k(cp_btu_lb_f)
                * thickness_m
                / 1000.0;
            assert!(
                (spec.layers[0].capacitance_kj_m2_k - expected_c).abs() < 1e-9,
                "{text}: {} vs {expected_c}",
                spec.layers[0].capacitance_kj_m2_k
            );
        }
    }

    /// An absent type defaults to solid concrete, matching OpenStudio-HPXML.
    #[test]
    fn absent_type_defaults_to_solid_concrete() {
        let spec = resolve_foundation_wall_spec(
            &wall("<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>"),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");
        let expected = 0.2032 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5);
        assert!((spec.layers[0].resistance_m2_k_w - expected).abs() < 1e-12);
    }

    /// An unknown structure type fails closed naming the type.
    #[test]
    fn unknown_structure_type_fails_closed() {
        let err = resolve_foundation_wall_spec(
            &wall("<Type>adamantium</Type>"),
            FoundationWallStrip::BelowGrade,
        )
        .expect_err("an unknown type must fail");
        assert!(err.to_string().contains("adamantium"), "{err}");
    }

    /// An exterior insulation layer declared over the whole height appears in
    /// both strips; a layer declared only over the above-grade portion appears
    /// only there, preserving the exterior-before-structure ordering.
    #[test]
    fn insulation_intervals_intersect_each_strip() {
        let body = "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                    <Insulation><Layer><InstallationType>continuous - exterior</InstallationType>\
                    <NominalRValue>10</NominalRValue>\
                    <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                    <DistanceToBottomOfInsulation>1.0</DistanceToBottomOfInsulation>\
                    </Layer></Insulation>";
        let above = resolve_foundation_wall_spec(&wall(body), FoundationWallStrip::AboveGrade)
            .expect("above-grade resolves");
        let below = resolve_foundation_wall_spec(&wall(body), FoundationWallStrip::BelowGrade)
            .expect("below-grade resolves");
        let r10 = conv::r_value_ip_to_si(10.0);
        assert_eq!(above.layers.len(), 2, "exterior insulation plus structure");
        assert!((above.layers[0].resistance_m2_k_w - r10).abs() < 1e-9);
        assert_eq!(below.layers.len(), 1, "structure alone below grade");
        assert!((below.layers[0].resistance_m2_k_w - below.r_wall_m2_k_w()).abs() < 1e-12);
    }

    /// An interior insulation layer sits inside the structure, after it in the
    /// exterior-to-interior stack.
    #[test]
    fn interior_insulation_follows_the_structure() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                 <Insulation><Layer><InstallationType>continuous - interior</InstallationType>\
                 <NominalRValue>10</NominalRValue>\
                 <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                 <DistanceToBottomOfInsulation>8.0</DistanceToBottomOfInsulation>\
                 </Layer></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");
        assert_eq!(spec.layers.len(), 2);
        let r10 = conv::r_value_ip_to_si(10.0);
        assert!((spec.layers[1].resistance_m2_k_w - r10).abs() < 1e-9);
        assert!(spec.layers[0].resistance_m2_k_w < spec.layers[1].resistance_m2_k_w);
    }

    /// A partial-height insulation layer reduces to the parallel-path
    /// effective resistance and carries coverage-weighted capacitance.
    #[test]
    fn partial_height_insulation_uses_the_parallel_path_effective_resistance() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>4.0</DepthBelowGrade>\
                 <Insulation><Layer><InstallationType>continuous - interior</InstallationType>\
                 <NominalRValue>10</NominalRValue>\
                 <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                 <DistanceToBottomOfInsulation>2.0</DistanceToBottomOfInsulation>\
                 </Layer></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");
        let structure = spec.layers[0].resistance_m2_k_w;
        let r10 = conv::r_value_ip_to_si(10.0);
        // The below-grade strip is [4, 8] ft (length 4 ft); the layer covers
        // [0, 2] ft, none of it, so no insulation reaches the strip.
        assert_eq!(spec.layers.len(), 1, "no below-grade overlap");
        assert!((structure - spec.r_wall_m2_k_w()).abs() < 1e-12);

        let above = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>4.0</DepthBelowGrade>\
                 <Insulation><Layer><InstallationType>continuous - interior</InstallationType>\
                 <NominalRValue>10</NominalRValue>\
                 <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                 <DistanceToBottomOfInsulation>2.0</DistanceToBottomOfInsulation>\
                 </Layer></Insulation>",
            ),
            FoundationWallStrip::AboveGrade,
        )
        .expect("the above-grade strip resolves");
        // Above-grade strip [0, 4] ft: coverage 0.5.
        let expected = 1.0 / (0.5 / (structure + r10) + 0.5 / structure);
        assert!(
            (above.r_wall_m2_k_w() - expected).abs() < 1e-9,
            "{} vs {expected}",
            above.r_wall_m2_k_w()
        );
    }

    /// Complementary insulation intervals each add resistance only where they
    /// are declared; their union must not make both layers effective everywhere.
    #[test]
    fn disjoint_insulation_layers_add_resistance_only_inside_their_intervals() {
        let body = "<Height>8.0</Height><DepthBelowGrade>4.0</DepthBelowGrade>\
                    <Insulation>\
                    <Layer><InstallationType>continuous - exterior</InstallationType>\
                    <NominalRValue>10</NominalRValue>\
                    <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                    <DistanceToBottomOfInsulation>2.0</DistanceToBottomOfInsulation></Layer>\
                    <Layer><InstallationType>continuous - interior</InstallationType>\
                    <NominalRValue>10</NominalRValue>\
                    <DistanceToTopOfInsulation>2.0</DistanceToTopOfInsulation>\
                    <DistanceToBottomOfInsulation>4.0</DistanceToBottomOfInsulation></Layer>\
                    </Insulation>";
        let spec = resolve_foundation_wall_spec(&wall(body), FoundationWallStrip::AboveGrade)
            .expect("the above-grade strip resolves");

        let structure = 0.2032 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5);
        let r10 = conv::r_value_ip_to_si(10.0);
        assert!(
            (spec.r_wall_m2_k_w() - (structure + r10)).abs() < 1e-9,
            "each half has one R-10 layer, not both: {} vs {}",
            spec.r_wall_m2_k_w(),
            structure + r10
        );
    }

    /// An assembly R-value strips the HPXML interior film, the structure, and
    /// the finish, placing the remainder as exterior insulation.
    #[test]
    fn assembly_r_strips_film_structure_and_finish() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                 <InteriorFinish><Type>gypsum board</Type></InteriorFinish>\
                 <Insulation><AssemblyEffectiveRValue>20.0</AssemblyEffectiveRValue></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");
        let structure = 0.2032 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5);
        let finish = 0.0127 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(1.1112);
        let assembly = conv::r_value_ip_to_si(20.0);
        let expected_ins = assembly - HPXML_INTERIOR_WALL_FILM_R_M2_K_W - structure - finish;
        assert_eq!(
            spec.layers.len(),
            3,
            "exterior insulation, structure, finish"
        );
        assert!((spec.layers[0].resistance_m2_k_w - expected_ins).abs() < 1e-9);
        assert!((spec.layers[1].resistance_m2_k_w - structure).abs() < 1e-12);
        assert!((spec.layers[2].resistance_m2_k_w - finish).abs() < 1e-12);
    }

    /// An assembly R-value at or below the interior film fails closed.
    #[test]
    fn assembly_r_at_or_below_the_film_fails_closed() {
        for r_ip in ["0.5", "0.6"] {
            let err = resolve_foundation_wall_spec(
                &wall(&format!(
                    "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                     <Insulation><AssemblyEffectiveRValue>{r_ip}</AssemblyEffectiveRValue>\
                     </Insulation>"
                )),
                FoundationWallStrip::BelowGrade,
            )
            .expect_err("a sub-film assembly R must fail");
            assert!(err.to_string().contains("AssemblyEffectiveRValue"), "{err}");
        }
    }

    /// An insulation interval outside the wall fails closed naming the wall.
    #[test]
    fn out_of_range_insulation_interval_fails_closed() {
        let err = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                 <Insulation><Layer><NominalRValue>10</NominalRValue>\
                 <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                 <DistanceToBottomOfInsulation>9.0</DistanceToBottomOfInsulation>\
                 </Layer></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect_err("an interval above the height must fail");
        assert!(err.to_string().contains("FW1"), "{err}");
    }

    /// An unrecognized installation type fails closed.
    #[test]
    fn unknown_installation_type_fails_closed() {
        let err = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                 <Insulation><Layer><InstallationType>continuous - sideways</InstallationType>\
                 <NominalRValue>10</NominalRValue></Layer></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect_err("an unknown installation type must fail");
        assert!(err.to_string().contains("sideways"), "{err}");
    }

    /// Physical wall and finish thicknesses are not optional zero/negative
    /// placeholders: accepting either can create a negative RC layer or
    /// silently discard part of the declared assembly.
    #[test]
    fn non_positive_structure_or_finish_thickness_fails_closed() {
        for body in [
            "<Thickness>0</Thickness>",
            "<Thickness>-1</Thickness>",
            "<InteriorFinish><Type>gypsum board</Type><Thickness>-0.5</Thickness></InteriorFinish>",
        ] {
            let err = resolve_foundation_wall_spec(
                &wall(&format!(
                    "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>{body}"
                )),
                FoundationWallStrip::BelowGrade,
            )
            .expect_err("a non-positive physical thickness must fail");
            assert!(err.to_string().contains("Thickness"), "{err}");
        }
    }

    /// `<Type>none</Type>` and a zero finish thickness both yield no finish.
    #[test]
    fn none_interior_finish_is_absent() {
        for body in [
            "<InteriorFinish><Type>none</Type></InteriorFinish>",
            "<InteriorFinish><Type>gypsum board</Type><Thickness>0</Thickness></InteriorFinish>",
        ] {
            let spec = resolve_foundation_wall_spec(
                &wall(&format!(
                    "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>{body}"
                )),
                FoundationWallStrip::BelowGrade,
            )
            .expect("the wall spec resolves");
            assert_eq!(spec.layers.len(), 1, "structure alone");
        }
    }

    /// The rigid-insulation capacitance computed by the prior positional
    /// tuple unpack. Its misleading local names made the effective order
    /// conductivity * density * specific heat, which must remain bit-identical.
    fn prior_rigid_insulation_capacitance(resistance_m2_k_w: f64, coverage: f64) -> f64 {
        conv::conductivity_btu_in_h_ft2_f_to_w_m_k(0.204)
            * conv::density_lb_ft3_to_kg_m3(2.0)
            * conv::specific_heat_btu_lb_f_to_j_kg_k(0.29)
            * resistance_m2_k_w
            * coverage
            / 1000.0
    }

    /// Each rigid insulation property matches the OpenStudio-HPXML
    /// `BaseMaterial.InsulationRigid` SI value.
    #[test]
    fn rigid_insulation_properties_match_hpxml_insulation_rigid_si_values() {
        let props = rigid_insulation_properties();
        assert_eq!(
            props.conductivity_w_m_k,
            conv::conductivity_btu_in_h_ft2_f_to_w_m_k(0.204)
        );
        assert_eq!(props.density_kg_m3, conv::density_lb_ft3_to_kg_m3(2.0));
        assert_eq!(
            props.specific_heat_j_kg_k,
            conv::specific_heat_btu_lb_f_to_j_kg_k(0.29)
        );
    }

    /// The assembly-effective path's insulation capacitance is bitwise
    /// identical to the prior positional tuple computation.
    #[test]
    fn assembly_effective_capacitance_is_bitwise_invariant_to_the_prior_tuple_order() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>7.0</DepthBelowGrade>\
                 <InteriorFinish><Type>gypsum board</Type></InteriorFinish>\
                 <Insulation><AssemblyEffectiveRValue>20.0</AssemblyEffectiveRValue></Insulation>",
            ),
            FoundationWallStrip::BelowGrade,
        )
        .expect("the wall spec resolves");

        let structure = 0.2032 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5);
        let finish = 0.0127 / conv::conductivity_btu_in_h_ft2_f_to_w_m_k(1.1112);
        let r_ins =
            conv::r_value_ip_to_si(20.0) - HPXML_INTERIOR_WALL_FILM_R_M2_K_W - structure - finish;
        let expected = prior_rigid_insulation_capacitance(r_ins, 1.0);
        assert_eq!(spec.layers.len(), 3, "insulation, structure, finish");
        assert_eq!(
            spec.layers[0].capacitance_kj_m2_k.to_bits(),
            expected.to_bits()
        );
    }

    /// The layered path's insulation capacitance is bitwise identical to the
    /// prior positional tuple computation, including the coverage factor for
    /// a layer covering half of the above-grade strip.
    #[test]
    fn layered_capacitance_is_bitwise_invariant_to_the_prior_tuple_order() {
        let spec = resolve_foundation_wall_spec(
            &wall(
                "<Height>8.0</Height><DepthBelowGrade>4.0</DepthBelowGrade>\
                 <Insulation><Layer><InstallationType>continuous - exterior</InstallationType>\
                 <NominalRValue>10</NominalRValue>\
                 <DistanceToTopOfInsulation>0.0</DistanceToTopOfInsulation>\
                 <DistanceToBottomOfInsulation>2.0</DistanceToBottomOfInsulation>\
                 </Layer></Insulation>",
            ),
            FoundationWallStrip::AboveGrade,
        )
        .expect("the wall spec resolves");

        let r10 = conv::r_value_ip_to_si(10.0);
        let expected = prior_rigid_insulation_capacitance(r10, 0.5);
        assert_eq!(spec.layers.len(), 2, "exterior insulation plus structure");
        assert_eq!(
            spec.layers[0].capacitance_kj_m2_k.to_bits(),
            expected.to_bits()
        );
    }
}
