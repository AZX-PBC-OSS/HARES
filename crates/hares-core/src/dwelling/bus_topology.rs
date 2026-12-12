//! Roster-frozen electrical bus topology.
//!
//! A dwelling's electrical buses are the utility service bus
//! ([`BusId::MAIN`]) plus any non-main sub-buses named by equipment
//! declarations. [`BusTopology`] derives, from the live equipment roster,
//! which buses exist, which equipment backs each bus during a utility
//! outage, how buses partition into island components, and the bottom-up
//! storage order. It is rebuilt whenever the roster changes and frozen per
//! roster state, so the per-step path only reads it.
//!
//! The topology fails closed at assembly on a shape the model cannot
//! represent: a non-main generator, a non-main bidirectional (V2G) EV, a
//! standalone PV on a sub-bus, two sources claiming one sub-bus, or a
//! topology cycle. An empty backed sub-bus is a warning, not an error:
//! loads may be added after the source, so incremental assembly stays
//! possible.

use hares_equipment::Equipment;
use hares_types::{BusId, EndUse, HaresError, Warning};

/// One bus's frozen place in the topology.
#[derive(Clone, Copy, Debug)]
struct BusNode {
    bus_id: BusId,
    /// The equipment index backing this bus during an outage, `None` when
    /// the bus follows its parent (or is the unbacked main bus).
    backing_source: Option<usize>,
    /// The island component this bus belongs to. Buses that share a source
    /// share a component; a bus with no source belongs to the main bus's
    /// component.
    component: u16,
}

/// The roster-frozen electrical bus topology.
#[derive(Debug, Default)]
pub(crate) struct BusTopology {
    /// Declared buses, ascending by [`BusId`] (main bus first when
    /// declared, which it always is).
    buses: Vec<BusId>,
    /// Per-bus nodes, parallel to `buses`.
    nodes: Vec<BusNode>,
    /// The equipment indices that back the main bus during an outage. More
    /// than one is allowed (a battery and a generator both energize the main
    /// bus, and their availability is ORed); a sub-bus has exactly one
    /// backing source.
    main_sources: Vec<usize>,
    /// One representative non-main output bus per equipment, parallel to the
    /// roster. A source's explicit non-main scope forms one component, so any
    /// of its output buses identifies that component for island dispatch.
    output_buses: Vec<Option<BusId>>,
    /// The number of distinct island components (component ids `0..count`).
    component_count: u16,
    /// Equipment indices ordered bottom-up by bus depth (deepest first),
    /// tie-broken by roster position. The coordinated storage phase steps
    /// in this order so an upstream source sees its downstream storage in
    /// the same step.
    bottom_up: Vec<usize>,
}

/// The result of building a topology: the topology itself, the structured
/// warnings an empty backed sub-bus raises, and the full set of buses those
/// warnings cover (so a later roster change does not repeat them).
pub(crate) struct BusTopologyBuild {
    pub(crate) topology: BusTopology,
    pub(crate) empty_backed_bus_warnings: Vec<Warning>,
    pub(crate) warned_empty_backed_buses: Vec<BusId>,
}

impl BusTopology {
    /// The declared buses, ascending.
    pub(crate) fn buses(&self) -> &[BusId] {
        &self.buses
    }

    /// Whether the dwelling carries any non-main sub-bus.
    pub(crate) fn has_sub_buses(&self) -> bool {
        self.buses.len() > 1
    }

    /// The number of distinct island components.
    pub(crate) fn component_count(&self) -> u16 {
        self.component_count
    }

    /// The component id of `bus`, `None` when the bus is undeclared.
    pub(crate) fn component_of(&self, bus: BusId) -> Option<u16> {
        self.node_of(bus).map(|node| node.component)
    }

    /// The equipment index backing `bus`, `None` when the bus follows its
    /// parent or is undeclared.
    pub(crate) fn backing_source(&self, bus: BusId) -> Option<usize> {
        self.node_of(bus).and_then(|node| node.backing_source)
    }

    /// The equipment indices backing the main bus during an outage.
    pub(crate) fn main_sources(&self) -> &[usize] {
        &self.main_sources
    }

    /// A non-main output bus backed by `source_idx`, if it has one. The bus
    /// identifies the source's output component during island dispatch.
    pub(crate) fn output_bus(&self, source_idx: usize) -> Option<BusId> {
        self.output_buses.get(source_idx).copied().flatten()
    }

    /// Whether `bus` belongs to the same island component as the main bus.
    /// Such a bus follows the main bus rather than forming its own island.
    /// An undeclared bus is never a declared bus's component.
    pub(crate) fn follows_main(&self, bus: BusId) -> bool {
        matches!(
            (self.component_of(bus), self.component_of(BusId::MAIN)),
            (Some(component), Some(main)) if component == main
        )
    }

    /// The equipment indices ordered bottom-up by bus depth (deepest
    /// first), tie-broken by roster position.
    pub(crate) fn bottom_up(&self) -> &[usize] {
        &self.bottom_up
    }

    fn node_of(&self, bus: BusId) -> Option<&BusNode> {
        self.buses
            .binary_search(&bus)
            .ok()
            .map(|idx| &self.nodes[idx])
    }
}

/// The buses an equipment backs during a utility outage, or `None` when it
/// is not an island source. A source with no explicit `backed_buses` scope
/// backs every declared bus; a source's explicit scope names its output
/// component.
fn source_scope(eq: &dyn Equipment, all_buses: &[BusId]) -> Option<Vec<BusId>> {
    if let Some(list) = eq.backed_buses() {
        return Some(list.to_vec());
    }
    eq.is_island_source_capable().then(|| all_buses.to_vec())
}

/// Builds the topology from the live roster, rejecting a shape the model
/// cannot represent and reporting empty backed sub-buses. `warned` names
/// the backed buses an earlier build already warned about, so a warning is
/// raised at most once per bus.
///
/// # Errors
///
/// [`HaresError::Equipment`] naming the offending equipment and bus when a
/// non-main generator, V2G EV, or standalone PV is declared, when two
/// sources claim one sub-bus, when the backing graph has a cycle, or when
/// an automatically controlled battery serves a sub-bus.
pub(crate) fn build(
    equipment: &[&dyn Equipment],
    warned: &[BusId],
) -> Result<BusTopologyBuild, HaresError> {
    // Every bus named by an equipment's own wiring or by a source's scope.
    let mut buses = vec![BusId::MAIN];
    for eq in equipment {
        let own = eq.electrical_bus_id();
        if !own.is_main() {
            buses.push(own);
        }
        if let Some(scope) = eq.backed_buses() {
            buses.extend(scope.iter().copied());
        }
    }
    buses.sort_unstable();
    buses.dedup();

    // The source scope of every equipment, computed once: `None` marks a
    // load, `Some(buses)` an island source and the buses it backs.
    let scopes: Vec<Option<Vec<BusId>>> = equipment
        .iter()
        .map(|eq| source_scope(*eq, &buses))
        .collect();

    // Per-bus placement rules that hold regardless of the source graph.
    for eq in equipment {
        let own = eq.electrical_bus_id();
        let name = &eq.descriptor().name;
        let end_use = &eq.descriptor().end_use;
        if own.is_main() {
            continue;
        }
        if *end_use == EndUse::GENERATOR {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is a generator wired to sub-bus {own}: a \
                 generator is a main-bus source and cannot be placed on a \
                 sub-bus"
            )));
        }
        if *end_use == EndUse::PV {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is a standalone PV array wired to sub-bus \
                 {own}: a standalone PV array cannot be placed on a sub-bus; \
                 use a DC-coupled PV array on a hybrid battery instead"
            )));
        }
        if eq.supports_bidirectional_power() {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is a bidirectional (V2G) source wired to \
                 sub-bus {own}: a V2G vehicle must feed the main bus, not a \
                 sub-bus"
            )));
        }
    }

    // Assign each bus to the source that backs it. A sub-bus claimed twice
    // is two sources on one component, which the model cannot resolve.
    let mut nodes: Vec<BusNode> = buses
        .iter()
        .map(|&bus_id| BusNode {
            bus_id,
            backing_source: None,
            component: 0,
        })
        .collect();
    let mut parents: Vec<Option<BusId>> = vec![None; buses.len()];
    let mut component_count: u16 = 1;
    let mut main_sources: Vec<usize> = Vec::new();
    for (idx, eq) in equipment.iter().enumerate() {
        let Some(scope) = &scopes[idx] else {
            continue;
        };
        let own = eq.electrical_bus_id();
        let component = component_count;
        component_count = component_count.checked_add(1).ok_or_else(|| {
            HaresError::Equipment(
                "electrical bus topology carries more island components than the \
                 model can index"
                    .to_string(),
            )
        })?;
        for bus in scope {
            let bus = *bus;
            let Some(pos) = buses.binary_search(&bus).ok() else {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}' backs undeclared bus {bus}",
                    eq.descriptor().name
                )));
            };
            if bus.is_main() {
                // Several sources may back the main bus (a battery and a
                // generator, a V2G vehicle): they share the main component
                // and their availability is ORed.
                if nodes[pos].backing_source.is_none() {
                    nodes[pos].component = component;
                    nodes[pos].backing_source = Some(idx);
                }
                main_sources.push(idx);
                continue;
            }
            if let Some(existing) = nodes[pos].backing_source {
                return Err(HaresError::Equipment(format!(
                    "bus {bus} is backed by both '{}' and '{}': two island sources \
                     on one sub-bus component cannot be resolved; scope each source \
                     to disjoint buses",
                    equipment[existing].descriptor().name,
                    eq.descriptor().name
                )));
            }
            nodes[pos].backing_source = Some(idx);
            nodes[pos].component = component;
            // A bus a source backs draws from the source's own bus; the
            // source's home bus draws from the main bus.
            parents[pos] = if own == bus {
                Some(BusId::MAIN)
            } else {
                Some(own)
            };
        }
    }

    // An unclaimed bus follows the main bus.
    let main_component = nodes
        .iter()
        .find(|node| node.bus_id.is_main())
        .map(|node| node.component)
        .unwrap_or(0);
    for (pos, node) in nodes.iter_mut().enumerate() {
        if node.backing_source.is_none() && !node.bus_id.is_main() {
            node.component = main_component;
            parents[pos] = Some(BusId::MAIN);
        }
    }

    // Depth by walking parents; a walk that does not reach the main bus
    // within the bus count is a cycle.
    let mut depths = vec![0u16; buses.len()];
    for (pos, node) in nodes.iter().enumerate() {
        let mut depth = 0u16;
        let mut cur = node.bus_id;
        let mut steps = 0usize;
        while !cur.is_main() {
            let Some(bus_pos) = buses.binary_search(&cur).ok() else {
                return Err(HaresError::Equipment(format!(
                    "electrical bus topology references undeclared bus {cur}"
                )));
            };
            let Some(parent) = parents[bus_pos] else {
                return Err(HaresError::Equipment(format!(
                    "electrical bus {cur} has no path to the main bus: the backing \
                     graph is malformed"
                )));
            };
            cur = parent;
            depth = depth.saturating_add(1);
            steps += 1;
            if steps > buses.len() {
                return Err(HaresError::Equipment(format!(
                    "electrical bus topology contains a cycle through bus {}: a \
                     backed bus cannot transitively back itself",
                    node.bus_id
                )));
            }
        }
        depths[pos] = depth;
    }

    // A backed non-main bus with no load is a warning, not an error:
    // equipment may be added after the source. Warn once per bus.
    let mut empty_backed_bus_warnings = Vec::new();
    let mut warned_empty_backed_buses: Vec<BusId> = warned.to_vec();
    for node in &nodes {
        if node.bus_id.is_main() || node.backing_source.is_none() {
            continue;
        }
        let has_load = equipment
            .iter()
            .enumerate()
            .any(|(idx, eq)| scopes[idx].is_none() && eq.electrical_bus_id() == node.bus_id);
        if !has_load && !warned_empty_backed_buses.contains(&node.bus_id) {
            warned_empty_backed_buses.push(node.bus_id);
            empty_backed_bus_warnings.push(Warning::new(
                "bus_topology",
                format!(
                    "backed sub-bus {} has no loads attached: the source backs an \
                     empty bus until loads are added",
                    node.bus_id
                ),
            ));
        }
    }

    // Bottom-up storage order: every equipment, deepest bus first.
    let depth_by_equipment: Vec<u16> = equipment
        .iter()
        .map(|eq| {
            buses
                .binary_search(&eq.electrical_bus_id())
                .ok()
                .map_or(0, |pos| depths[pos])
        })
        .collect();
    let mut bottom_up: Vec<usize> = (0..equipment.len()).collect();
    bottom_up.sort_by(|&a, &b| {
        depth_by_equipment[b]
            .cmp(&depth_by_equipment[a])
            .then(a.cmp(&b))
    });

    let mut output_buses = vec![None; equipment.len()];
    for node in &nodes {
        if node.bus_id.is_main() {
            continue;
        }
        if let Some(source_idx) = node.backing_source {
            output_buses[source_idx].get_or_insert(node.bus_id);
        }
    }

    Ok(BusTopologyBuild {
        topology: BusTopology {
            buses,
            nodes,
            main_sources,
            output_buses,
            component_count,
            bottom_up,
        },
        empty_backed_bus_warnings,
        warned_empty_backed_buses,
    })
}
