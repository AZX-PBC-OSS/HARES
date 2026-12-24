//! The HPXML source order of a plant's space-conditioning systems, and the
//! per-axis aggregate load-fraction check the resolver enforces at the HPXML
//! boundary.
//!
//! OpenStudio-HPXML builds its `ZoneHVAC:EquipmentList` order in
//! `get_hpxml_hvac_systems` (`hvac.rb`); this module reproduces that order as
//! per-axis ranks so a multi-system dwelling can dispatch in the source's
//! precedence order, and rejects a zone whose non-backup systems serve more
//! than the permitted aggregate of one axis.

use std::collections::HashSet;

use super::HpxmlError;
use super::building::XmlNode;
use super::elements::{
    BACKUP_SYSTEM, COOLING_SYSTEM_TYPE, DISTRIBUTION_SYSTEM, HEATING_SYSTEM_TYPE,
};
use super::validation::ValidationError;
use super::xml_helpers::{child_text, element_id, parse_named_type};

/// The OpenStudio-HPXML maximum per-axis aggregate load fraction: a zone's
/// non-backup systems on one axis may serve at most this much of the load
/// (`EPvalidator.sch`).
const AGGREGATE_FRACTION_MAX: f64 = 1.01;

/// The per-axis HPXML source-sequence ranks of one plant's systems, indexed
/// by each system's document position within its kind.
///
/// OpenStudio-HPXML walks the plant as: every `CoolingSystem` in document
/// order, each paired with the central furnace sharing its
/// `HVACDistribution`; then every remaining non-backup `HeatingSystem` in
/// document order; then every `HeatPump`, stably sorted by its
/// `BackupSystem/@idref` (absent first, present in lexicographic order);
/// then any separate heat-pump backup heating systems. HARES ranks the backup
/// heating systems but does not resolve their graph.
///
/// The ranks are per axis: the paired furnace takes a heating rank at its
/// cooling partner's position, so it precedes the unpaired heating systems,
/// each heat pump keeps one rank on each axis, and a `HeatingSystem` resolved
/// as dual-axis `Ideal HVAC` also takes a cooling-axis rank at its heating
/// group position (strictly after standalone `CoolingSystem` entries and
/// before `HeatPump` entries).
pub(super) struct HvacSequenceRanks {
    /// Heating-axis rank per `HeatingSystem` document index.
    pub(super) heating: Vec<u32>,
    /// Cooling-axis rank per `HeatingSystem` document index for dual-axis
    /// `Ideal HVAC` systems (`None` for heating-only systems).
    pub(super) heating_cooling: Vec<Option<u32>>,
    /// Rank per `CoolingSystem` document index.
    pub(super) cooling: Vec<u32>,
    /// Cooling-axis rank per `HeatPump` document index.
    pub(super) heat_pump_cooling: Vec<u32>,
    /// Heating-axis rank per `HeatPump` document index.
    pub(super) heat_pump_heating: Vec<u32>,
}

/// Whether a `HeatingSystemType` name resolves to HARES's dual-axis
/// `Ideal HVAC` equipment class.
pub(super) fn is_ideal_hvac_heating_type(system_type: &str) -> bool {
    matches!(system_type.trim(), "IdealHVAC" | "Ideal HVAC" | "IdealHvac")
}

/// Whether a `HeatingSystem` XML element resolves to HARES's dual-axis
/// `Ideal HVAC` equipment class.
fn is_ideal_hvac_heating_node(heating: &XmlNode) -> bool {
    parse_named_type(heating, &HEATING_SYSTEM_TYPE)
        .as_deref()
        .is_some_and(is_ideal_hvac_heating_type)
}

/// The `DistributionSystem/@idref` a heating or cooling system references,
/// when it declares one.
pub(super) fn distribution_idref(system: &XmlNode) -> Option<&str> {
    system
        .child(&DISTRIBUTION_SYSTEM)
        .and_then(|node| node.attrs.get("idref"))
        .map(String::as_str)
}

/// Whether this heating element is the ducted electric-resistance form that
/// resolves as an electric furnace.
pub(super) fn is_ducted_electric_resistance(system: &XmlNode) -> bool {
    parse_named_type(system, &HEATING_SYSTEM_TYPE).as_deref() == Some("ElectricResistance")
        && distribution_idref(system).is_some()
}

/// The `BackupSystem/@idref` a heat pump references, when it declares a
/// separate backup heating system.
fn backup_system_idref(heat_pump: &XmlNode) -> Option<&str> {
    heat_pump
        .child(&BACKUP_SYSTEM)
        .and_then(|node| node.attrs.get("idref"))
        .map(String::as_str)
}

/// The IDs of the `HeatingSystem` elements a heat pump names as its separate
/// backup. OpenStudio-HPXML excludes these from the mid-list heating group
/// and places them last; HARES ranks them but does not resolve their graph.
pub(super) fn heat_pump_backup_ids(heat_pump_nodes: &[&XmlNode]) -> HashSet<String> {
    heat_pump_nodes
        .iter()
        .filter_map(|heat_pump| backup_system_idref(heat_pump).map(str::to_string))
        .collect()
}

/// Whether `heating` is a heat pump's separate backup heating system.
pub(super) fn is_heat_pump_backup(heating: &XmlNode, backup_heating_ids: &HashSet<String>) -> bool {
    element_id(heating).is_some_and(|id| backup_heating_ids.contains(&id))
}

pub(super) fn compute_hvac_sequence_ranks(
    heating_nodes: &[&XmlNode],
    cooling_nodes: &[&XmlNode],
    heat_pump_nodes: &[&XmlNode],
    backup_heating_ids: &HashSet<String>,
) -> HvacSequenceRanks {
    // Pair each central air conditioner with the non-backup furnace on its
    // distribution (OpenStudio-HPXML's `attached_heating_system`).
    let mut paired_heating: Vec<Option<usize>> = vec![None; heating_nodes.len()];
    for (cooling_idx, cooling) in cooling_nodes.iter().enumerate() {
        if child_text(cooling, &COOLING_SYSTEM_TYPE).as_deref() != Some("central air conditioner") {
            continue;
        }
        let Some(distribution) = distribution_idref(cooling) else {
            continue;
        };
        if let Some(heating_idx) = heating_nodes.iter().position(|heating| {
            !is_heat_pump_backup(heating, backup_heating_ids)
                && distribution_idref(heating) == Some(distribution)
                && (parse_named_type(heating, &HEATING_SYSTEM_TYPE).as_deref() == Some("Furnace")
                    || is_ducted_electric_resistance(heating))
        }) {
            paired_heating[heating_idx] = Some(cooling_idx);
        }
    }

    let mut heating = vec![0u32; heating_nodes.len()];
    let mut heating_cooling = vec![None; heating_nodes.len()];
    let mut cooling = vec![0u32; cooling_nodes.len()];
    let mut heat_pump_cooling = vec![0u32; heat_pump_nodes.len()];
    let mut heat_pump_heating = vec![0u32; heat_pump_nodes.len()];
    let mut next_heating = 0u32;
    let mut next_cooling = 0u32;

    for (cooling_idx, rank) in cooling.iter_mut().enumerate() {
        *rank = next_cooling;
        next_cooling += 1;
        if let Some(heating_idx) = paired_heating
            .iter()
            .position(|paired| *paired == Some(cooling_idx))
        {
            heating[heating_idx] = next_heating;
            next_heating += 1;
        }
    }
    for (heating_idx, heating_node) in heating_nodes.iter().enumerate() {
        if paired_heating[heating_idx].is_some()
            || is_heat_pump_backup(heating_node, backup_heating_ids)
        {
            continue;
        }
        heating[heating_idx] = next_heating;
        next_heating += 1;
        if is_ideal_hvac_heating_node(heating_node) {
            heating_cooling[heating_idx] = Some(next_cooling);
            next_cooling += 1;
        }
    }
    // `sort_by` is stable, so heat pumps sharing a `BackupSystem/@idref`
    // (including the absent reference, sorted as "") keep document order.
    let mut heat_pump_order: Vec<usize> = (0..heat_pump_nodes.len()).collect();
    heat_pump_order.sort_by(|&a, &b| {
        backup_system_idref(heat_pump_nodes[a])
            .unwrap_or("")
            .cmp(backup_system_idref(heat_pump_nodes[b]).unwrap_or(""))
    });
    for &heat_pump_idx in &heat_pump_order {
        heat_pump_cooling[heat_pump_idx] = next_cooling;
        next_cooling += 1;
        heat_pump_heating[heat_pump_idx] = next_heating;
        next_heating += 1;
    }
    // Separate heat-pump backup heating systems rank last, after every heat
    // pump, matching OpenStudio-HPXML's final group.
    for (heating_idx, heating_node) in heating_nodes.iter().enumerate() {
        if is_heat_pump_backup(heating_node, backup_heating_ids) {
            heating[heating_idx] = next_heating;
            next_heating += 1;
            if is_ideal_hvac_heating_node(heating_node) {
                heating_cooling[heating_idx] = Some(next_cooling);
                next_cooling += 1;
            }
        }
    }

    HvacSequenceRanks {
        heating,
        heating_cooling,
        cooling,
        heat_pump_cooling,
        heat_pump_heating,
    }
}

/// Reject a per-axis aggregate of non-backup load fractions above the
/// OpenStudio-HPXML maximum, naming the zone, axis, sum, and participating
/// system IDs. A sum in `(1.0, 1.01]` is accepted as rounding and never
/// clamped.
pub(super) fn validate_aggregate_load_fraction(
    zone_id: u16,
    axis: &str,
    field: &str,
    fractions: &[(String, f64)],
) -> std::result::Result<(), HpxmlError> {
    let sum: f64 = fractions.iter().map(|(_, fraction)| *fraction).sum();
    if sum <= AGGREGATE_FRACTION_MAX {
        return Ok(());
    }
    let ids: Vec<&str> = fractions.iter().map(|(id, _)| id.as_str()).collect();
    Err(HpxmlError::SchemaValidation(ValidationError::new(
        field,
        format!(
            "zone {zone_id} {axis} load fractions across systems {ids:?} sum to \
             {sum}, above the maximum {AGGREGATE_FRACTION_MAX}; the non-backup \
             {field} values on one zone and axis must not exceed {AGGREGATE_FRACTION_MAX}"
        ),
    )))
}
