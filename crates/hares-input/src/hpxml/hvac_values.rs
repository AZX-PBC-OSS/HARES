//! The strictly scoped `Systems/HVAC` reader.
//!
//! This module is the single source of truth for space-conditioning
//! capacities and raw efficiency ratings. It walks only
//! `Systems/HVAC` (`HVACPlant` when present, otherwise `HVAC`) and never
//! reads a water heater, a mechanical-ventilation pre-heater, or an
//! integrated heating system, so a water heater's capacity cannot be
//! mistaken for a space-conditioning capacity.
//!
//! Consumers: the building projections (`Building::hvac_capacity_w`,
//! `seer2`, `hspf2`), `validate_building_ranges`, and `resolve_hvac`.

use hares_types::parse_trimmed_f64;

use super::HpxmlError;
use super::building::{ValueKind, XmlNode, parse_value_with_units};
use super::elements::*;
use super::xml_helpers::element_id;

/// The three space-conditioning system elements under `Systems/HVAC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HvacSystemKind {
    HeatingSystem,
    CoolingSystem,
    HeatPump,
}

impl HvacSystemKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            HvacSystemKind::HeatingSystem => "HeatingSystem",
            HvacSystemKind::CoolingSystem => "CoolingSystem",
            HvacSystemKind::HeatPump => "HeatPump",
        }
    }
}

/// The axis an efficiency rating applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EfficiencyChannel {
    Heating,
    Cooling,
    BackupHeating,
}

/// One HPXML efficiency metric: the typed form of the `<Units>` token.
///
/// The variants are explicit so a future seasonal metric (for example a
/// CSPF channel) extends the enum with compiler-enforced exhaustiveness
/// rather than a stringly-typed fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EfficiencyMetric {
    Seer,
    Seer2,
    Eer,
    Eer2,
    Ceer,
    KwPerTon,
    Hspf,
    Hspf2,
    Afue,
    Percent,
    Cop,
}

impl EfficiencyMetric {
    /// The canonical HPXML `<Units>` spelling.
    pub(super) fn unit_label(self) -> &'static str {
        match self {
            EfficiencyMetric::Seer => "SEER",
            EfficiencyMetric::Seer2 => "SEER2",
            EfficiencyMetric::Eer => "EER",
            EfficiencyMetric::Eer2 => "EER2",
            EfficiencyMetric::Ceer => "CEER",
            EfficiencyMetric::KwPerTon => "kW/ton",
            EfficiencyMetric::Hspf => "HSPF",
            EfficiencyMetric::Hspf2 => "HSPF2",
            EfficiencyMetric::Afue => "AFUE",
            EfficiencyMetric::Percent => "Percent",
            EfficiencyMetric::Cop => "COP",
        }
    }

    /// The domain validation error field this metric reports under.
    pub(super) fn error_field(self) -> &'static str {
        match self {
            EfficiencyMetric::Seer => "SEER",
            EfficiencyMetric::Seer2 => "SEER2",
            EfficiencyMetric::Eer => "EER",
            EfficiencyMetric::Eer2 => "EER2",
            EfficiencyMetric::Ceer => "CEER",
            EfficiencyMetric::KwPerTon => "CoolingEfficiency",
            EfficiencyMetric::Hspf => "HSPF",
            EfficiencyMetric::Hspf2 => "HSPF2",
            EfficiencyMetric::Afue => "AFUE",
            EfficiencyMetric::Percent => "HeatingEfficiency",
            EfficiencyMetric::Cop => "COP",
        }
    }
}

/// One raw efficiency rating read from a system.
///
/// `is_legacy_direct` records that the rating came from a non-standard
/// direct child (`SEER`, `HSPF2`, ...) rather than a standard
/// `Annual*Efficiency` element. Legacy children are read only when the
/// system declares no annual element on that axis. The resolver uses the
/// flag to choose the generic channel's primary rating; every per-metric
/// channel carries the effective value from either source.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct HvacEfficiency {
    pub(super) channel: EfficiencyChannel,
    pub(super) metric: EfficiencyMetric,
    pub(super) value: f64,
    pub(super) is_legacy_direct: bool,
}

/// One space-conditioning system's scoped capacities and efficiency ratings.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct HvacSystem {
    pub(super) id: Option<String>,
    pub(super) kind: HvacSystemKind,
    pub(super) heating_capacity_w: Option<f64>,
    pub(super) cooling_capacity_w: Option<f64>,
    pub(super) backup_heating_capacity_w: Option<f64>,
    /// The heating load fraction the system serves, when it declares one.
    /// Only a `HeatingSystem` or `HeatPump` carries this axis.
    pub(super) fraction_heat_load_served: Option<f64>,
    /// The cooling load fraction the system serves, when it declares one.
    /// Only a `CoolingSystem` or `HeatPump` carries this axis.
    pub(super) fraction_cool_load_served: Option<f64>,
    pub(super) efficiencies: Vec<HvacEfficiency>,
}

impl HvacSystem {
    /// The system's rating for one metric, if it declares one.
    pub(super) fn rating(&self, metric: EfficiencyMetric) -> Option<&HvacEfficiency> {
        self.efficiencies.iter().find(|r| r.metric == metric)
    }
}

/// Extract every space-conditioning system under `Systems/HVAC` in document
/// order.
///
/// Malformed or non-finite capacities, malformed or out-of-range load
/// fractions, unrecognized or channel-mismatched efficiency units, and
/// duplicate identical metrics on the same system and axis are rejected with
/// `HpxmlError`. A document with no `Systems/HVAC` yields an empty vector.
pub(super) fn extract_hvac_systems(details: &XmlNode) -> Result<Vec<HvacSystem>, HpxmlError> {
    let Some(plant) = scoped_plant(details) else {
        return Ok(Vec::new());
    };

    let mut systems = Vec::new();
    for (child, kind) in system_children(plant) {
        systems.push(extract_system(child, kind)?);
    }
    Ok(systems)
}

/// The direct space-conditioning system nodes of one kind under `Systems/HVAC`,
/// in document order. The resolver iterates these so its traversal matches the
/// extraction scope exactly, instead of searching the whole `Systems/HVAC`
/// subtree.
pub(super) fn system_nodes(details: &XmlNode, kind: HvacSystemKind) -> Vec<&XmlNode> {
    let Some(plant) = scoped_plant(details) else {
        return Vec::new();
    };
    system_children(plant)
        .filter_map(|(node, node_kind)| (node_kind == kind).then_some(node))
        .collect()
}

/// `Systems/HVAC`'s `HVACPlant` child when present, otherwise `Systems/HVAC`
/// itself: the two layouts HPXML permits for a plant.
fn scoped_plant(details: &XmlNode) -> Option<&XmlNode> {
    let hvac = details.path(&[&SYSTEMS, &HVAC])?;
    Some(hvac.child(&HVAC_PLANT).unwrap_or(hvac))
}

/// The plant's direct `HeatingSystem`, `CoolingSystem`, and `HeatPump`
/// children in document order. A lookalike such as `IntegratedHeatingSystem`
/// or a nested `MechanicalVentilation` value is not a space-conditioning
/// system and is skipped.
fn system_children(plant: &XmlNode) -> impl Iterator<Item = (&XmlNode, HvacSystemKind)> {
    const CHOICES: [&HpxmlElement; 3] = [&HEATING_SYSTEM, &COOLING_SYSTEM, &HEAT_PUMP];
    plant.children.iter().filter_map(move |child| {
        let element = child.declared_choice(&CHOICES)?;
        let kind = match element.name {
            "HeatingSystem" => HvacSystemKind::HeatingSystem,
            "CoolingSystem" => HvacSystemKind::CoolingSystem,
            "HeatPump" => HvacSystemKind::HeatPump,
            // Unreachable: `CHOICES` names exactly the three matched above.
            _ => return None,
        };
        Some((child, kind))
    })
}

/// The first declared primary heating capacity across the systems, or the
/// first primary cooling capacity when no heating capacity is declared.
///
/// This is the legacy whole-building duct-leakage scalar the dwelling
/// solver's fan-flow estimate reads; it deliberately excludes backup
/// capacities and every non-space-conditioning system.
pub(super) fn legacy_whole_building_capacity_w(systems: &[HvacSystem]) -> Option<f64> {
    let heating = systems.iter().find_map(|s| s.heating_capacity_w);
    let cooling = systems.iter().find_map(|s| s.cooling_capacity_w);
    heating.or(cooling)
}

/// The first system's value for one metric, in document order.
pub(super) fn first_metric_value(systems: &[HvacSystem], metric: EfficiencyMetric) -> Option<f64> {
    systems
        .iter()
        .find_map(|system| system.rating(metric).map(|rating| rating.value))
}

pub(super) fn extract_system(
    node: &XmlNode,
    kind: HvacSystemKind,
) -> Result<HvacSystem, HpxmlError> {
    let heating_capacity_w =
        parse_value_with_units(node.child(&HEATING_CAPACITY), ValueKind::Power)?;
    let cooling_capacity_w =
        parse_value_with_units(node.child(&COOLING_CAPACITY), ValueKind::Power)?;
    // Backup capacity is a heat-pump concept; a heating or cooling system
    // carrying one is not a space-conditioning primary capacity.
    let backup_heating_capacity_w = if kind == HvacSystemKind::HeatPump {
        parse_value_with_units(node.child(&BACKUP_HEATING_CAPACITY), ValueKind::Power)?
    } else {
        None
    };

    let fraction_heat_load_served = if matches!(
        kind,
        HvacSystemKind::HeatingSystem | HvacSystemKind::HeatPump
    ) {
        extract_load_fraction(
            node,
            kind,
            &FRACTION_HEAT_LOAD_SERVED,
            &FRACTION_HEATING_LOAD_SERVED,
        )?
    } else {
        None
    };
    let fraction_cool_load_served = if matches!(
        kind,
        HvacSystemKind::CoolingSystem | HvacSystemKind::HeatPump
    ) {
        extract_load_fraction(
            node,
            kind,
            &FRACTION_COOL_LOAD_SERVED,
            &FRACTION_COOLING_LOAD_SERVED,
        )?
    } else {
        None
    };

    let mut efficiencies = Vec::new();
    collect_efficiencies(node, kind, &mut efficiencies)?;

    Ok(HvacSystem {
        id: element_id(node),
        kind,
        heating_capacity_w,
        cooling_capacity_w,
        backup_heating_capacity_w,
        fraction_heat_load_served,
        fraction_cool_load_served,
        efficiencies,
    })
}

/// Read one load-fraction axis, fail-closed.
///
/// The child element is resolved before its text is parsed, so a present but
/// malformed canonical element is rejected rather than masked by a valid
/// legacy alias or treated as absent. An absent element yields `Ok(None)`; a
/// present element must carry a finite number within `[0.0, 1.0]` inclusive
/// (both endpoints are valid per the HPXML `Fraction_simple` type).
fn extract_load_fraction(
    system: &XmlNode,
    kind: HvacSystemKind,
    canonical: &'static HpxmlElement,
    alias: &'static HpxmlElement,
) -> Result<Option<f64>, HpxmlError> {
    let (node, element) = match system.child(canonical) {
        Some(node) => (node, canonical),
        None => match system.child(alias) {
            Some(node) => (node, alias),
            None => return Ok(None),
        },
    };
    let received = node.text.trim();
    let Some(value) = parse_trimmed_f64(received) else {
        return Err(invalid_field(
            system,
            kind,
            element.name,
            received,
            "the load fraction must be a finite number",
        ));
    };
    if !(0.0..=1.0).contains(&value) {
        return Err(invalid_field(
            system,
            kind,
            element.name,
            received,
            "the load fraction must be within [0.0, 1.0]",
        ));
    }
    Ok(Some(value))
}

/// Collect every efficiency rating a system declares.
///
/// Standard `Annual*Efficiency` children are read first; a legacy direct
/// child is read only when the system declares no annual element on that
/// axis. `BackupAnnualHeatingEfficiency` is read on a heat pump.
fn collect_efficiencies(
    node: &XmlNode,
    kind: HvacSystemKind,
    out: &mut Vec<HvacEfficiency>,
) -> Result<(), HpxmlError> {
    let has_annual_cooling = node.child(&ANNUAL_COOLING_EFFICIENCY).is_some();
    let has_annual_heating = node.child(&ANNUAL_HEATING_EFFICIENCY).is_some();

    for annual in node.children_named(&ANNUAL_COOLING_EFFICIENCY) {
        let (metric, value) = read_annual_rating(
            annual,
            &ANNUAL_COOLING_EFFICIENCY,
            EfficiencyChannel::Cooling,
            node,
            kind,
        )?;
        push_rating(
            out,
            EfficiencyChannel::Cooling,
            metric,
            value,
            false,
            node,
            kind,
        )?;
    }
    for annual in node.children_named(&ANNUAL_HEATING_EFFICIENCY) {
        let (metric, value) = read_annual_rating(
            annual,
            &ANNUAL_HEATING_EFFICIENCY,
            EfficiencyChannel::Heating,
            node,
            kind,
        )?;
        push_rating(
            out,
            EfficiencyChannel::Heating,
            metric,
            value,
            false,
            node,
            kind,
        )?;
    }
    if kind == HvacSystemKind::HeatPump {
        for annual in node.children_named(&BACKUP_ANNUAL_HEATING_EFFICIENCY) {
            let (metric, value) = read_annual_rating(
                annual,
                &BACKUP_ANNUAL_HEATING_EFFICIENCY,
                EfficiencyChannel::BackupHeating,
                node,
                kind,
            )?;
            push_rating(
                out,
                EfficiencyChannel::BackupHeating,
                metric,
                value,
                false,
                node,
                kind,
            )?;
        }
    }

    for (element, metric, channel) in legacy_metrics(kind) {
        if (channel == EfficiencyChannel::Cooling && has_annual_cooling)
            || (channel == EfficiencyChannel::Heating && has_annual_heating)
        {
            continue;
        }
        for legacy in node.children_named(element) {
            let Some(value) = parse_trimmed_f64(&legacy.text) else {
                return Err(invalid_field(
                    node,
                    kind,
                    element.name,
                    legacy.text.trim(),
                    "legacy direct efficiency value must be a finite number",
                ));
            };
            push_rating(out, channel, metric, value, true, node, kind)?;
        }
    }
    Ok(())
}

/// The legacy direct-child metrics a system kind reads, with the channel
/// each feeds. `COP` is a cooling metric on a cooling system and a heating
/// metric elsewhere.
fn legacy_metrics(
    kind: HvacSystemKind,
) -> Vec<(&'static HpxmlElement, EfficiencyMetric, EfficiencyChannel)> {
    use EfficiencyChannel::{Cooling, Heating};
    use EfficiencyMetric::*;
    let cooling: [(&'static HpxmlElement, EfficiencyMetric); 5] = [
        (&SEER, Seer),
        (&SEER_2, Seer2),
        (&EER, Eer),
        (&EER_2, Eer2),
        (&COP, Cop),
    ];
    let heating: [(&'static HpxmlElement, EfficiencyMetric); 4] =
        [(&HSPF, Hspf), (&HSPF_2, Hspf2), (&AFUE, Afue), (&COP, Cop)];
    match kind {
        HvacSystemKind::CoolingSystem => cooling
            .iter()
            .map(|(element, metric)| (*element, *metric, Cooling))
            .collect(),
        HvacSystemKind::HeatingSystem => heating
            .iter()
            .map(|(element, metric)| (*element, *metric, Heating))
            .collect(),
        HvacSystemKind::HeatPump => cooling[..4]
            .iter()
            .map(|(element, metric)| (*element, *metric, Cooling))
            .chain(
                heating
                    .iter()
                    .map(|(element, metric)| (*element, *metric, Heating)),
            )
            .collect(),
    }
}

/// Read one `Annual*Efficiency` element's metric and value, rejecting an
/// unrecognized unit, a unit that does not belong to the element's channel,
/// and a missing or malformed value.
fn read_annual_rating(
    annual: &XmlNode,
    annual_element: &'static HpxmlElement,
    channel: EfficiencyChannel,
    system: &XmlNode,
    kind: HvacSystemKind,
) -> Result<(EfficiencyMetric, f64), HpxmlError> {
    let path = annual_element.name;
    let Some(units_node) = annual.child(&UNITS) else {
        return Err(invalid_field(
            system,
            kind,
            path,
            "",
            "the annual efficiency element is missing its <Units> child",
        ));
    };
    let units = units_node.text.trim();
    let Some(metric) = metric_from_unit(units) else {
        return Err(invalid_field(
            system,
            kind,
            path,
            units,
            "unrecognized efficiency <Units>; expected a known HPXML efficiency metric",
        ));
    };
    if !channel_accepts(channel, metric) {
        return Err(invalid_field(
            system,
            kind,
            path,
            units,
            "the efficiency <Units> does not belong to this element's channel",
        ));
    }
    let Some(value_node) = annual.child(&VALUE) else {
        return Err(invalid_field(
            system,
            kind,
            path,
            units,
            "the annual efficiency element is missing its <Value> child",
        ));
    };
    let Some(value) = parse_trimmed_f64(&value_node.text) else {
        return Err(invalid_field(
            system,
            kind,
            path,
            value_node.text.trim(),
            "the annual efficiency <Value> must be a finite number",
        ));
    };
    Ok((metric, value))
}

fn metric_from_unit(units: &str) -> Option<EfficiencyMetric> {
    match units.trim().to_ascii_uppercase().as_str() {
        "SEER" => Some(EfficiencyMetric::Seer),
        "SEER2" => Some(EfficiencyMetric::Seer2),
        "EER" => Some(EfficiencyMetric::Eer),
        "EER2" => Some(EfficiencyMetric::Eer2),
        "CEER" => Some(EfficiencyMetric::Ceer),
        "KW/TON" => Some(EfficiencyMetric::KwPerTon),
        "HSPF" => Some(EfficiencyMetric::Hspf),
        "HSPF2" => Some(EfficiencyMetric::Hspf2),
        "AFUE" => Some(EfficiencyMetric::Afue),
        "PERCENT" => Some(EfficiencyMetric::Percent),
        "COP" => Some(EfficiencyMetric::Cop),
        _ => None,
    }
}

fn channel_accepts(channel: EfficiencyChannel, metric: EfficiencyMetric) -> bool {
    use EfficiencyMetric::*;
    match channel {
        EfficiencyChannel::Cooling => {
            matches!(metric, Seer | Seer2 | Eer | Eer2 | Ceer | KwPerTon | Cop)
        }
        EfficiencyChannel::Heating => {
            matches!(metric, Hspf | Hspf2 | Afue | Percent | Cop)
        }
        EfficiencyChannel::BackupHeating => matches!(metric, Afue | Percent | Cop),
    }
}

fn push_rating(
    out: &mut Vec<HvacEfficiency>,
    channel: EfficiencyChannel,
    metric: EfficiencyMetric,
    value: f64,
    is_legacy_direct: bool,
    system: &XmlNode,
    kind: HvacSystemKind,
) -> Result<(), HpxmlError> {
    if out
        .iter()
        .any(|rating| rating.channel == channel && rating.metric == metric)
    {
        return Err(invalid_field(
            system,
            kind,
            "Systems/HVAC",
            metric.unit_label(),
            "duplicate efficiency metric on the same system and axis",
        ));
    }
    out.push(HvacEfficiency {
        channel,
        metric,
        value,
        is_legacy_direct,
    });
    Ok(())
}

fn invalid_field(
    system: &XmlNode,
    kind: HvacSystemKind,
    path: &'static str,
    value_received: &str,
    reason: &'static str,
) -> HpxmlError {
    HpxmlError::InvalidField {
        path,
        system_kind: kind.label(),
        system_id: element_id(system).unwrap_or_else(|| "unknown".to_string()),
        value_received: value_received.to_string(),
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;
    use crate::hpxml::elements::{BUILDING, BUILDING_DETAILS};

    /// Extract the `Systems/HVAC` systems from a full HPXML wrapper around
    /// `systems_xml`.
    fn extract(systems_xml: &str) -> Result<Vec<HvacSystem>, HpxmlError> {
        let xml = format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      {systems_xml}
    </BuildingDetails>
  </Building>
</HPXML>"#
        );
        let root = parse_xml_document(&xml).expect("XML parses");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("BuildingDetails");
        extract_hvac_systems(details)
    }

    fn cooling_system(inner: &str) -> String {
        format!(
            "<Systems><HVAC><CoolingSystem><SystemIdentifier id=\"C1\"/>{inner}</CoolingSystem></HVAC></Systems>"
        )
    }

    fn heat_pump(inner: &str) -> String {
        format!(
            "<Systems><HVAC><HeatPump><SystemIdentifier id=\"HP1\"/>{inner}</HeatPump></HVAC></Systems>"
        )
    }

    fn heating_system(inner: &str) -> String {
        format!(
            "<Systems><HVAC><HeatingSystem><SystemIdentifier id=\"H1\"/>{inner}</HeatingSystem></HVAC></Systems>"
        )
    }

    fn extract_one(systems_xml: &str) -> HvacSystem {
        let systems = extract(systems_xml).expect("the document must be valid");
        assert_eq!(systems.len(), 1, "exactly one system, got {systems:?}");
        systems.into_iter().next().expect("one system")
    }

    /// Every axis accepts an absent element, both inclusive endpoints, interior
    /// values, and the legacy alias; a system kind reads only the axes it owns.
    #[test]
    fn load_fraction_accepts_absent_endpoints_interior_values_and_aliases() {
        let cases: Vec<(String, Option<f64>, Option<f64>)> = vec![
            (heating_system(""), None, None),
            (
                heating_system("<FractionHeatLoadServed>0.0</FractionHeatLoadServed>"),
                Some(0.0),
                None,
            ),
            (
                heating_system("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>"),
                Some(1.0),
                None,
            ),
            (
                heating_system("<FractionHeatLoadServed>0.42</FractionHeatLoadServed>"),
                Some(0.42),
                None,
            ),
            (
                heating_system("<FractionHeatingLoadServed>0.7</FractionHeatingLoadServed>"),
                Some(0.7),
                None,
            ),
            (cooling_system(""), None, None),
            (
                cooling_system("<FractionCoolLoadServed>0.0</FractionCoolLoadServed>"),
                None,
                Some(0.0),
            ),
            (
                cooling_system("<FractionCoolLoadServed>1.0</FractionCoolLoadServed>"),
                None,
                Some(1.0),
            ),
            (
                cooling_system("<FractionCoolLoadServed>0.25</FractionCoolLoadServed>"),
                None,
                Some(0.25),
            ),
            (
                cooling_system("<FractionCoolingLoadServed>0.6</FractionCoolingLoadServed>"),
                None,
                Some(0.6),
            ),
            (heat_pump(""), None, None),
            (
                heat_pump(
                    "<FractionHeatLoadServed>0.8</FractionHeatLoadServed>\
                     <FractionCoolLoadServed>0.7</FractionCoolLoadServed>",
                ),
                Some(0.8),
                Some(0.7),
            ),
            (
                heat_pump("<FractionHeatLoadServed>0.3</FractionHeatLoadServed>"),
                Some(0.3),
                None,
            ),
            (
                heat_pump("<FractionCoolLoadServed>0.9</FractionCoolLoadServed>"),
                None,
                Some(0.9),
            ),
            (
                heat_pump(
                    "<FractionHeatingLoadServed>0.6</FractionHeatingLoadServed>\
                     <FractionCoolingLoadServed>0.5</FractionCoolingLoadServed>",
                ),
                Some(0.6),
                Some(0.5),
            ),
        ];
        for (xml, expected_heat, expected_cool) in cases {
            let system = extract_one(&xml);
            assert_eq!(
                system.fraction_heat_load_served, expected_heat,
                "heating axis for {xml}"
            );
            assert_eq!(
                system.fraction_cool_load_served, expected_cool,
                "cooling axis for {xml}"
            );
        }
    }

    /// A present canonical element wins over a valid legacy alias.
    #[test]
    fn valid_canonical_load_fraction_takes_precedence_over_the_alias() {
        let system = extract_one(&heating_system(
            "<FractionHeatLoadServed>0.25</FractionHeatLoadServed>\
             <FractionHeatingLoadServed>0.75</FractionHeatingLoadServed>",
        ));
        assert_eq!(system.fraction_heat_load_served, Some(0.25));
    }

    /// Malformed text, non-finite values, and out-of-range values are rejected,
    /// naming the element, system kind, system id, and received value.
    #[test]
    fn load_fraction_rejects_malformed_non_finite_and_out_of_range_values() {
        let cases: Vec<(String, &str, &str, &str, &str)> = vec![
            (
                heating_system("<FractionHeatLoadServed>abc</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "abc",
            ),
            (
                heating_system("<FractionHeatLoadServed></FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "",
            ),
            (
                heating_system("<FractionHeatLoadServed>NaN</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "NaN",
            ),
            (
                heating_system("<FractionHeatLoadServed>inf</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "inf",
            ),
            (
                heating_system("<FractionHeatLoadServed>-inf</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "-inf",
            ),
            (
                heating_system("<FractionHeatLoadServed>-0.1</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "-0.1",
            ),
            (
                heating_system("<FractionHeatLoadServed>1.1</FractionHeatLoadServed>"),
                "HeatingSystem",
                "H1",
                "FractionHeatLoadServed",
                "1.1",
            ),
            (
                cooling_system("<FractionCoolLoadServed>-1</FractionCoolLoadServed>"),
                "CoolingSystem",
                "C1",
                "FractionCoolLoadServed",
                "-1",
            ),
            (
                cooling_system("<FractionCoolingLoadServed>1.0001</FractionCoolingLoadServed>"),
                "CoolingSystem",
                "C1",
                "FractionCoolingLoadServed",
                "1.0001",
            ),
            (
                heat_pump("<FractionHeatLoadServed>1.5</FractionHeatLoadServed>"),
                "HeatPump",
                "HP1",
                "FractionHeatLoadServed",
                "1.5",
            ),
            (
                heat_pump("<FractionCoolLoadServed>NaN</FractionCoolLoadServed>"),
                "HeatPump",
                "HP1",
                "FractionCoolLoadServed",
                "NaN",
            ),
        ];
        for (xml, kind, id, element, received) in cases {
            let err = extract(&xml).expect_err("an invalid load fraction must be rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, element, "element path for {xml}");
                    assert_eq!(system_kind, kind, "system kind for {xml}");
                    assert_eq!(system_id, id, "system id for {xml}");
                    assert_eq!(value_received, received, "received value for {xml}");
                }
                other => panic!("expected InvalidField for {xml}, got {other}"),
            }
        }
    }

    /// A present but malformed canonical element must not be masked by a valid
    /// legacy alias: the child element is resolved before its text is parsed.
    #[test]
    fn malformed_canonical_load_fraction_is_not_masked_by_a_valid_alias() {
        for (xml, element) in [
            (
                heating_system(
                    "<FractionHeatLoadServed>abc</FractionHeatLoadServed>\
                     <FractionHeatingLoadServed>0.5</FractionHeatingLoadServed>",
                ),
                "FractionHeatLoadServed",
            ),
            (
                cooling_system(
                    "<FractionCoolLoadServed>2.0</FractionCoolLoadServed>\
                     <FractionCoolingLoadServed>0.5</FractionCoolingLoadServed>",
                ),
                "FractionCoolLoadServed",
            ),
            (
                heat_pump(
                    "<FractionHeatLoadServed>abc</FractionHeatLoadServed>\
                     <FractionHeatingLoadServed>0.5</FractionHeatingLoadServed>",
                ),
                "FractionHeatLoadServed",
            ),
        ] {
            let err = extract(&xml)
                .expect_err("a malformed canonical element must not fall back to the alias");
            match err {
                HpxmlError::InvalidField { path, .. } => {
                    assert_eq!(
                        path, element,
                        "the canonical element must be the one reported"
                    );
                }
                other => panic!("expected InvalidField for {xml}, got {other}"),
            }
        }
    }

    /// A water heater's `HeatingCapacity` is not a space-conditioning
    /// capacity, even when it dwarfs any real HVAC load.
    #[test]
    fn water_heater_capacity_is_not_extracted() {
        let systems = extract(
            r#"<Systems><WaterHeating><WaterHeatingSystem>
                 <SystemIdentifier id="WH1"/>
                 <HeatingCapacity units="Btu/h">250000</HeatingCapacity>
               </WaterHeatingSystem></WaterHeating></Systems>"#,
        )
        .expect("a water-heater-only document is valid");
        assert!(
            systems.is_empty(),
            "no space-conditioning system is present, got {systems:?}"
        );
    }

    /// Lookalike capacities and ratings outside the direct HVAC plant system
    /// children cannot affect extraction, even when their own values are bad.
    #[test]
    fn mechanical_and_integrated_heating_values_are_out_of_scope() {
        let systems = extract(
            r#"<Systems>
                 <MechanicalVentilation><VentilationFans><VentilationFan>
                   <PreHeating><HeatingCapacity units="ton">3</HeatingCapacity></PreHeating>
                   <PreCooling><AnnualCoolingEfficiency><Units>SEER2</Units><Value>55</Value></AnnualCoolingEfficiency></PreCooling>
                 </VentilationFan></VentilationFans></MechanicalVentilation>
                 <HVAC><HVACPlant>
                   <IntegratedHeatingSystem>
                     <HeatingCapacity>250000</HeatingCapacity>
                     <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>55</Value></AnnualHeatingEfficiency>
                   </IntegratedHeatingSystem>
                   <HeatPump><SystemIdentifier id="HP1"/><HeatingCapacity>40000</HeatingCapacity></HeatPump>
                 </HVACPlant></HVAC>
               </Systems>"#,
        )
        .expect("out-of-scope lookalikes must not be read as HVAC systems");
        assert_eq!(systems.len(), 1);
        assert_eq!(systems[0].id.as_deref(), Some("HP1"));
        assert_eq!(
            legacy_whole_building_capacity_w(&systems),
            Some(hares_physics::units::power_btu_h_to_w(40_000.0))
        );
        assert_eq!(first_metric_value(&systems, EfficiencyMetric::Seer2), None);
        assert_eq!(first_metric_value(&systems, EfficiencyMetric::Hspf2), None);
    }

    /// Both the standard `Systems/HVAC/HVACPlant` layout and the minimal
    /// `Systems/HVAC` layout are read.
    #[test]
    fn both_hvac_layouts_are_read() {
        let plant = extract(
            r#"<Systems><HVAC><HVACPlant>
                 <HeatingSystem><SystemIdentifier id="H1"/><HeatingCapacity>40000</HeatingCapacity></HeatingSystem>
                 <CoolingSystem><SystemIdentifier id="C1"/><CoolingCapacity>36000</CoolingCapacity></CoolingSystem>
               </HVACPlant></HVAC></Systems>"#,
        )
        .expect("standard layout parses");
        assert_eq!(plant.len(), 2);
        assert_eq!(plant[0].kind, HvacSystemKind::HeatingSystem);
        assert_eq!(plant[1].kind, HvacSystemKind::CoolingSystem);

        let minimal = extract(
            r#"<Systems><HVAC>
                 <HeatingSystem><SystemIdentifier id="H1"/><HeatingCapacity>40000</HeatingCapacity></HeatingSystem>
               </HVAC></Systems>"#,
        )
        .expect("minimal layout parses");
        assert_eq!(minimal.len(), 1);
        assert_eq!(minimal[0].id.as_deref(), Some("H1"));
    }

    /// A standard `Annual*Efficiency` element takes precedence over a legacy
    /// direct child on the same axis, so the legacy value is never read.
    #[test]
    fn annual_efficiency_takes_precedence_over_legacy_direct_child() {
        let systems = extract(&cooling_system(
            r#"<AnnualCoolingEfficiency><Units>SEER2</Units><Value>55</Value></AnnualCoolingEfficiency>
               <SEER2>15</SEER2>"#,
        ))
        .expect("valid document");
        let seer2 = systems[0]
            .rating(EfficiencyMetric::Seer2)
            .expect("the annual SEER2 rating");
        assert_eq!(seer2.value, 55.0);
        assert!(
            !seer2.is_legacy_direct,
            "the rating must come from the standard annual element"
        );
    }

    /// Annual precedence is scoped to its axis: a standard cooling rating
    /// does not suppress the heat pump's legacy heating fallback.
    #[test]
    fn annual_precedence_on_one_axis_preserves_the_other_axis_fallback() {
        let systems = extract(&heat_pump(
            r#"<AnnualCoolingEfficiency><Units>SEER2</Units><Value>14</Value></AnnualCoolingEfficiency>
               <HSPF2>8</HSPF2>"#,
        ))
        .expect("valid dual-axis heat pump");
        assert_eq!(
            first_metric_value(&systems, EfficiencyMetric::Seer2),
            Some(14.0)
        );
        let hspf2 = systems[0]
            .rating(EfficiencyMetric::Hspf2)
            .expect("the heating axis still reads its legacy fallback");
        assert_eq!(hspf2.value, 8.0);
        assert!(hspf2.is_legacy_direct);
    }

    /// A legacy direct child is the fallback when no annual element exists
    /// on its axis.
    #[test]
    fn legacy_direct_child_is_the_axis_fallback() {
        let systems = extract(&cooling_system("<SEER2>15</SEER2>")).expect("valid document");
        let seer2 = systems[0]
            .rating(EfficiencyMetric::Seer2)
            .expect("the legacy SEER2 rating");
        assert_eq!(seer2.value, 15.0);
        assert!(seer2.is_legacy_direct);
    }

    /// `Annual*Efficiency` is `maxOccurs="unbounded"`; distinct metrics on
    /// one system are all collected.
    #[test]
    fn multi_entry_annual_efficiency_collects_distinct_metrics() {
        let systems = extract(&cooling_system(
            r#"<AnnualCoolingEfficiency><Units>EER</Units><Value>11.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#,
        ))
        .expect("valid document");
        assert_eq!(
            systems[0].rating(EfficiencyMetric::Eer).unwrap().value,
            11.0
        );
        assert_eq!(
            systems[0].rating(EfficiencyMetric::Seer).unwrap().value,
            16.0
        );
    }

    /// A transition-era pair (`SEER` plus `SEER2`) is collected, and the
    /// projection picks the `SEER2` metric deterministically.
    #[test]
    fn transition_pair_prefers_the_newer_metric() {
        let systems = extract(&cooling_system(
            r#"<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER2</Units><Value>14.0</Value></AnnualCoolingEfficiency>"#,
        ))
        .expect("valid document");
        assert_eq!(
            systems[0].rating(EfficiencyMetric::Seer).unwrap().value,
            16.0
        );
        assert_eq!(
            first_metric_value(&systems, EfficiencyMetric::Seer2),
            Some(14.0)
        );
    }

    /// COP is meaningful on heating, cooling, and backup heating. The same
    /// metric on distinct channels is not a duplicate.
    #[test]
    fn same_metric_on_distinct_channels_is_allowed() {
        let systems = extract(&heat_pump(
            r#"<AnnualCoolingEfficiency><Units>COP</Units><Value>3.5</Value></AnnualCoolingEfficiency>
               <AnnualHeatingEfficiency><Units>COP</Units><Value>3.8</Value></AnnualHeatingEfficiency>
               <BackupAnnualHeatingEfficiency><Units>COP</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>"#,
        ))
        .expect("the same metric on separate channels is valid");
        let values: Vec<(EfficiencyChannel, f64)> = systems[0]
            .efficiencies
            .iter()
            .map(|rating| (rating.channel, rating.value))
            .collect();
        assert_eq!(
            values,
            vec![
                (EfficiencyChannel::Cooling, 3.5),
                (EfficiencyChannel::Heating, 3.8),
                (EfficiencyChannel::BackupHeating, 1.0),
            ]
        );
    }

    #[test]
    fn duplicate_annual_metric_is_rejected() {
        let err = extract(&cooling_system(
            r#"<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>17.0</Value></AnnualCoolingEfficiency>"#,
        ))
        .expect_err("a duplicate metric must be rejected");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "{err}");
    }

    #[test]
    fn unrecognized_efficiency_unit_is_rejected() {
        let err = extract(&cooling_system(
            "<AnnualCoolingEfficiency><Units>SEER3</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
        ))
        .expect_err("an unknown unit must be rejected");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "{err}");
        assert!(err.to_string().contains("SEER3"), "{err}");
    }

    /// CSPF is not a recognized HPXML efficiency metric here: it is rejected
    /// at parse time rather than reaching the multi-speed lookup, so a CSPF
    /// rating can never be silently matched against a SEER row.
    #[test]
    fn cspf_efficiency_unit_is_rejected_at_parse_time() {
        let err = extract(&cooling_system(
            "<AnnualCoolingEfficiency><Units>CSPF</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
        ))
        .expect_err("CSPF must be rejected at parse time");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "{err}");
        assert!(err.to_string().contains("CSPF"), "{err}");
    }

    #[test]
    fn channel_mismatched_efficiency_unit_is_rejected() {
        // SEER is a cooling metric and cannot appear in AnnualHeatingEfficiency.
        let err = extract(
            r#"<Systems><HVAC><HeatingSystem><SystemIdentifier id="H1"/>
                 <AnnualHeatingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualHeatingEfficiency>
               </HeatingSystem></HVAC></Systems>"#,
        )
        .expect_err("a channel-mismatched unit must be rejected");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "{err}");
    }

    #[test]
    fn backup_annual_heating_efficiency_is_read_on_a_heat_pump() {
        let systems = extract(&heat_pump(
            r#"<BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>0.95</Value></BackupAnnualHeatingEfficiency>"#,
        ))
        .expect("valid document");
        let backup = systems[0]
            .efficiencies
            .iter()
            .find(|r| r.channel == EfficiencyChannel::BackupHeating)
            .expect("the backup rating");
        assert_eq!(backup.metric, EfficiencyMetric::Percent);
        assert_eq!(backup.value, 0.95);
    }

    #[test]
    fn backup_annual_heating_efficiency_rejects_seasonal_units() {
        let err = extract(&heat_pump(
            r#"<BackupAnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></BackupAnnualHeatingEfficiency>"#,
        ))
        .expect_err("HSPF does not apply to a backup strip");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "{err}");
    }

    /// The legacy whole-building capacity is the first primary heating
    /// capacity in document order, falling back to the first cooling
    /// capacity.
    #[test]
    fn legacy_capacity_prefers_heating_then_cooling_in_document_order() {
        let systems = extract(
            r#"<Systems><HVAC>
                 <CoolingSystem><SystemIdentifier id="C1"/><CoolingCapacity>24000</CoolingCapacity></CoolingSystem>
                 <HeatingSystem><SystemIdentifier id="H1"/><HeatingCapacity>40000</HeatingCapacity></HeatingSystem>
               </HVAC></Systems>"#,
        )
        .expect("valid document");
        // Heating wins even though cooling appears first.
        assert_eq!(
            legacy_whole_building_capacity_w(&systems),
            Some(hares_physics::units::power_btu_h_to_w(40_000.0))
        );

        let cooling_only = extract(
            r#"<Systems><HVAC>
                 <CoolingSystem><SystemIdentifier id="C1"/><CoolingCapacity>24000</CoolingCapacity></CoolingSystem>
               </HVAC></Systems>"#,
        )
        .expect("valid document");
        assert_eq!(
            legacy_whole_building_capacity_w(&cooling_only),
            Some(hares_physics::units::power_btu_h_to_w(24_000.0))
        );
    }

    /// Backup capacity never feeds the legacy whole-building scalar.
    #[test]
    fn backup_capacity_is_excluded_from_the_whole_building_scalar() {
        let systems = extract(&heat_pump(
            r#"<BackupHeatingCapacity>60000</BackupHeatingCapacity>"#,
        ))
        .expect("valid document");
        assert_eq!(
            systems[0].backup_heating_capacity_w,
            Some(hares_physics::units::power_btu_h_to_w(60_000.0))
        );
        assert_eq!(legacy_whole_building_capacity_w(&systems), None);
    }
}
