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
//! Component identity is canonical and step-conditional. A source's
//! canonical component key comes from its declared scope, so a surviving
//! component keeps its output-column identity across roster mutations. Each
//! bus carries an `own_component` [`BusId`], and
//! [`BusTopology::live_component_of`] walks a bypass UPS's input while
//! that input is energized, so two parallel bypass UPSes on a dead main
//! separate into disjoint islands while a live input couples them.
//!
//! The topology fails closed at assembly on a shape the model cannot
//! represent: a non-main generator, a non-main bidirectional (V2G) EV, a
//! standalone PV on a sub-bus, an unscoped whole-home island source (a
//! V2L EV or unscoped grid-forming battery) on a sub-bus, two sources
//! claiming one sub-bus, a multi-bus bypass UPS with no explicit scope, or
//! a topology cycle. An inline bypass UPS may overlap an upstream source's
//! scope when its input bus lies inside that scope: its output buses then
//! couple to the input bus's live component while that input is energized,
//! and form their own island when it dies. An empty backed sub-bus is a
//! warning, not an error: loads may be added after the source, so
//! incremental assembly stays possible.

use hares_equipment::Equipment;
use hares_types::{BusId, EndUse, EquipmentId, HaresError, Warning};

/// One bus's frozen place in the topology.
#[derive(Clone, Copy, Debug)]
struct BusNode {
    bus_id: BusId,
    /// The equipment index backing this bus during an outage, `None` when
    /// the bus follows its parent (or is the unbacked main bus).
    backing_source: Option<usize>,
    /// For a bypass UPS output bus, the AC input bus it couples to while
    /// that input is energized. `None` for every other bus.
    bypass_input: Option<BusId>,
    /// The canonical component root this bus belongs to when it is not
    /// coupled upstream through a live bypass input: `BusId::MAIN` for the
    /// main bus, an unbacked bus, or a bus backed by a main-bus source;
    /// otherwise the representative non-main [`BusId`] of the backing
    /// source's declared scope (the highest bus in it). Derived from the
    /// source's declared scope, not from the buses it currently backs, so it
    /// is stable when a nested bypass source takes over a lower bus.
    own_component: BusId,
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
    /// The distinct canonical island components, ascending. Always starts
    /// with `BusId::MAIN`; the slot of a component in this slice is the
    /// index the per-component output columns and the checkpoint use.
    components: Vec<BusId>,
    /// Flat CSR storage of each bypass UPS's transitive downstream buses,
    /// parallel to the roster: equipment `idx`'s slice is
    /// `bypass_downstream_buses[range]`. Every bus reachable from the
    /// UPS's declared backed-bus scope through the backing graph, so a nested
    /// bypass chain's load reaches the outer UPS's pass-through loads.
    bypass_downstream_buses: Vec<BusId>,
    bypass_downstream_ranges: Vec<std::ops::Range<usize>>,
    /// The declared buses ordered top-down by depth (main bus first, then
    /// each sub-bus above the sources that feed it), so the per-step
    /// energization pass resolves a bypass UPS input before its output.
    bus_depth_order: Vec<BusId>,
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

    /// The declared buses ordered top-down by depth (main bus first), so a
    /// bypass UPS input bus is resolved before the output bus it feeds.
    pub(crate) fn buses_top_down(&self) -> &[BusId] {
        &self.bus_depth_order
    }

    /// Whether the dwelling carries any non-main sub-bus.
    pub(crate) fn has_sub_buses(&self) -> bool {
        self.buses.len() > 1
    }

    /// The distinct canonical island components, ascending, always starting
    /// with `BusId::MAIN`.
    pub(crate) fn components(&self) -> &[BusId] {
        &self.components
    }

    /// The slot of `component` in [`Self::components`], `None` when the
    /// component is not declared.
    pub(crate) fn component_index(&self, component: BusId) -> Option<usize> {
        self.components.binary_search(&component).ok()
    }

    /// Whether `bus` is a declared bus in the topology.
    pub(crate) fn contains_bus(&self, bus: BusId) -> bool {
        self.node_of(bus).is_some()
    }

    /// The live island component `bus` dispatches into this step. Starting
    /// from `bus`, a bypass UPS output bus couples to its AC input bus while
    /// that input is energized, so the walk follows `bypass_input` edges
    /// until it reaches a bus whose input is dead or absent and returns that
    /// bus's canonical `own_component`. Two parallel bypass UPSes on a dead
    /// main therefore report disjoint components, while a live input couples
    /// the downstream bus into its upstream component. An undeclared bus has
    /// no component.
    pub(crate) fn live_component_of(
        &self,
        bus: BusId,
        grid: &hares_types::GridState,
    ) -> Option<BusId> {
        let mut node = self.node_of(bus)?;
        let mut steps = 0usize;
        while let Some(input) = node.bypass_input {
            if !grid.bus_energized(input) {
                break;
            }
            let Some(next) = self.node_of(input) else {
                break;
            };
            node = next;
            steps += 1;
            if steps > self.buses.len() {
                break;
            }
        }
        Some(node.own_component)
    }

    /// The equipment index backing `bus`, `None` when the bus follows its
    /// parent or is undeclared.
    pub(crate) fn backing_source(&self, bus: BusId) -> Option<usize> {
        self.node_of(bus).and_then(|node| node.backing_source)
    }

    /// The AC input bus a bypass UPS output bus couples to while that input
    /// is energized, `None` for every other bus.
    pub(crate) fn bypass_input(&self, bus: BusId) -> Option<BusId> {
        self.node_of(bus).and_then(|node| node.bypass_input)
    }

    /// The equipment indices backing the main bus during an outage.
    pub(crate) fn main_sources(&self) -> &[usize] {
        &self.main_sources
    }

    /// Each declared bus's outage energization chain as the equipment ids
    /// that can hold it up: the main bus lists every main source, and a
    /// sub-bus lists its own backing source plus every source feeding its
    /// bypass input chain. A roster change compares this against the previous
    /// topology, so it can tell a changed backing/coupling contract from an
    /// unchanged roster's retained step.
    pub(crate) fn energization_sources(
        &self,
        equipment_ids: &[EquipmentId],
    ) -> Vec<(BusId, Vec<EquipmentId>)> {
        self.buses
            .iter()
            .map(|&bus| {
                let mut sources = Vec::new();
                let mut cursor = Some(bus);
                let mut steps = 0usize;
                while let Some(current) = cursor {
                    if current.is_main() {
                        sources.extend(self.main_sources.iter().map(|&idx| equipment_ids[idx]));
                        break;
                    }
                    let Some(node) = self.node_of(current) else {
                        break;
                    };
                    if let Some(idx) = node.backing_source {
                        sources.push(equipment_ids[idx]);
                    }
                    steps += 1;
                    if steps >= self.nodes.len() {
                        break;
                    }
                    cursor = node.bypass_input;
                }
                sources.sort_unstable();
                sources.dedup();
                (bus, sources)
            })
            .collect()
    }

    /// A non-main output bus backed by `source_idx`, if it has one. The bus
    /// identifies the source's output component during island dispatch.
    pub(crate) fn output_bus(&self, source_idx: usize) -> Option<BusId> {
        self.output_buses.get(source_idx).copied().flatten()
    }

    /// Whether `bus` belongs to the main bus's canonical component. Such a
    /// bus follows the main bus rather than forming its own island. An
    /// undeclared bus is never a declared bus's component. Called only for
    /// non-bypass buses, whose coupling is static.
    pub(crate) fn follows_main(&self, bus: BusId) -> bool {
        self.node_of(bus)
            .is_some_and(|node| node.own_component.is_main())
    }

    /// The transitive downstream buses an inline bypass UPS carries through
    /// its pass-through path, or an empty slice for non-bypass equipment.
    /// Precomputed so the per-step pass-through load is one contiguous scan.
    pub(crate) fn bypass_downstream_buses(&self, source_idx: usize) -> &[BusId] {
        self.bypass_downstream_ranges
            .get(source_idx)
            .map_or(&[][..], |range| {
                &self.bypass_downstream_buses[range.clone()]
            })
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
/// non-main generator, V2G EV, or standalone PV is declared, when an
/// unscoped whole-home island source is wired to a sub-bus, when a
/// multi-bus bypass UPS declares no output scope, when a bypass UPS backs
/// its own non-main input bus, when two sources claim one sub-bus without
/// the bypass overlap rule, when the backing graph has a cycle, or when a
/// source backs an undeclared bus.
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
        // A multi-bus inline bypass UPS must scope its output explicitly:
        // `backed_buses: None` would mean every declared bus, which would
        // couple the whole home to the UPS rather than one backed component.
        // A single-bus bypass UPS may leave the scope absent.
        if eq.bypass_mode() && eq.backed_buses().is_none() && buses.len() > 1 {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is a bypass UPS with no backed_buses scope on a \
                 multi-bus dwelling: declare the non-main buses it backs so it does \
                 not couple the whole home"
            )));
        }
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
        // An island-capable source with no explicit scope backs every
        // declared bus, including MAIN. Wired to a non-main input it would
        // assign itself `all_buses` in `source_scope` and then fail the
        // MAIN-bus arm below with a misleading cycle diagnosis; reject it
        // here as the placement error it is.
        if eq.is_island_source_capable() && eq.backed_buses().is_none() {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is an unscoped whole-home island source wired to \
                 sub-bus {own}: a source that backs every bus cannot be placed on a \
                 sub-bus; place it on MAIN or declare an explicit backed_buses scope"
            )));
        }
        // A non-main inline bypass UPS cannot back its own AC input bus: doing
        // so creates a bypass_input self-edge on that bus instead of coupling
        // an upstream input to a distinct downstream sub-bus.
        if eq.bypass_mode() && eq.backed_buses().is_some_and(|scope| scope.contains(&own)) {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}' is a bypass UPS wired to {own} that also backs \
                 {own}: a non-main bypass UPS cannot back its own AC input bus; \
                 wire its input upstream or back a distinct downstream sub-bus"
            )));
        }
    }

    // Assign each bus to the source that backs it. A sub-bus claimed twice
    // is two sources on one component, which the model cannot resolve,
    // unless the downstream unit is an inline bypass UPS whose input lies in
    // the upstream source's scope (the pass-through couples them).
    let mut nodes: Vec<BusNode> = buses
        .iter()
        .map(|&bus_id| BusNode {
            bus_id,
            backing_source: None,
            bypass_input: None,
            own_component: BusId::MAIN,
        })
        .collect();
    let mut parents: Vec<Option<BusId>> = vec![None; buses.len()];
    let mut main_sources: Vec<usize> = Vec::new();
    for (idx, eq) in equipment.iter().enumerate() {
        let Some(scope) = &scopes[idx] else {
            continue;
        };
        let own = eq.electrical_bus_id();
        let bypass = eq.bypass_mode();
        for bus in scope {
            let bus = *bus;
            let Some(pos) = buses.binary_search(&bus).ok() else {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}' backs undeclared bus {bus}",
                    eq.descriptor().name
                )));
            };
            if bus.is_main() {
                // A source wired to a non-main input cannot back the MAIN
                // bus that input ultimately follows. That reverse claim
                // closes a backing cycle rather than describing a supported
                // whole-home placement.
                if !own.is_main() {
                    return Err(HaresError::Equipment(format!(
                        "electrical bus topology contains a cycle through '{}': its non-main \
                         input bus {own} cannot back MAIN, which feeds that input",
                        eq.descriptor().name,
                    )));
                }
                // Several sources may back the main bus (a battery and a
                // generator, a V2G vehicle): they share the main component
                // and their availability is ORed.
                if nodes[pos].backing_source.is_none() {
                    nodes[pos].backing_source = Some(idx);
                }
                main_sources.push(idx);
                continue;
            }
            match nodes[pos].backing_source {
                None => {
                    nodes[pos].backing_source = Some(idx);
                    if bypass {
                        nodes[pos].bypass_input = Some(own);
                    }
                    // A bus a source backs draws from the source's own bus;
                    // the source's home bus draws from the main bus.
                    parents[pos] = if own == bus {
                        Some(BusId::MAIN)
                    } else {
                        Some(own)
                    };
                }
                Some(existing) => {
                    // The overlap is legal when the new source is a bypass
                    // UPS whose input the existing source already backs, or
                    // the existing owner is a bypass UPS the new upstream
                    // source wraps.
                    let downstream_bypass =
                        bypass && scopes[existing].as_ref().is_some_and(|s| s.contains(&own));
                    let existing_bypass = equipment[existing].bypass_mode()
                        && scope.contains(&equipment[existing].electrical_bus_id());
                    if !(downstream_bypass || existing_bypass) {
                        return Err(HaresError::Equipment(format!(
                            "bus {bus} is backed by both '{}' and '{}': two island sources \
                             on one sub-bus component cannot be resolved; scope each source \
                             to disjoint buses",
                            equipment[existing].descriptor().name,
                            eq.descriptor().name
                        )));
                    }
                    // A downstream bypass UPS owns the bus's island when its
                    // input is dead. When the new source is the upstream
                    // wrapper, the existing downstream bypass retains ownership.
                    if downstream_bypass {
                        nodes[pos].backing_source = Some(idx);
                        nodes[pos].bypass_input = Some(own);
                        parents[pos] = if own == bus {
                            Some(BusId::MAIN)
                        } else {
                            Some(own)
                        };
                    }
                }
            }
        }
    }

    // An unclaimed bus follows the main bus.
    for (pos, node) in nodes.iter_mut().enumerate() {
        if node.backing_source.is_none() && !node.bus_id.is_main() {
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

    // Top-down bus order: the main bus first, then each bus above the source
    // that feeds it, tie-broken by bus id.
    let mut bus_depth_order: Vec<BusId> = buses.clone();
    bus_depth_order.sort_by_key(|&bus| {
        let pos = buses.binary_search(&bus).unwrap_or(0);
        (depths[pos], bus)
    });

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
                    node.bus_id.0
                ),
            ));
        }
    }

    // The representative non-main output bus per source, before the storage
    // order so a source's depth can follow the bus it actually feeds.
    let mut output_buses = vec![None; equipment.len()];
    for node in &nodes {
        if node.bus_id.is_main() {
            continue;
        }
        if let Some(source_idx) = node.backing_source {
            output_buses[source_idx].get_or_insert(node.bus_id);
        }
    }

    // Whether each source backs the main bus. A main-bus source's canonical
    // component is MAIN; a non-main source forms its own component.
    let backs_main: Vec<bool> = scopes
        .iter()
        .map(|scope| {
            scope
                .as_ref()
                .is_some_and(|b| b.iter().any(|bus| bus.is_main()))
        })
        .collect();

    // The canonical component root per non-main source: the highest non-main bus
    // in its declared scope. Read from the declared scope, not from the buses the
    // source currently backs, so a nested bypass source taking over a lower bus
    // does not re-key the surviving outer component onto the departed
    // component's output columns. A main-bus source's root is MAIN, so it has no
    // entry here. Nested sources can share a root while coupled through a
    // live input; declared-scope roots remain stable across ownership changes.
    let component_roots: Vec<Option<BusId>> = scopes
        .iter()
        .enumerate()
        .map(|(idx, scope)| {
            if backs_main[idx] {
                return None;
            }
            scope
                .as_ref()
                .and_then(|scope| scope.iter().copied().filter(|bus| !bus.is_main()).max())
        })
        .collect();

    // The canonical component root of every bus: MAIN for the main bus, an
    // unbacked bus, or a bus backed by a main-bus source; otherwise the backing
    // source's declared-scope root. Stable across roster mutations because it is
    // a bus id read from the declared scope, not a roster ordinal or a bus the
    // source currently backs.
    for node in &mut nodes {
        if node.bus_id.is_main() {
            continue;
        }
        node.own_component = match node.backing_source {
            Some(source_idx) if !backs_main[source_idx] => component_roots[source_idx]
                .expect("a non-main source backs at least one non-main bus"),
            _ => BusId::MAIN,
        };
    }
    let mut components: Vec<BusId> = nodes.iter().map(|node| node.own_component).collect();
    components.push(BusId::MAIN);
    components.sort_unstable();
    components.dedup();

    // Flat CSR of each bypass UPS's transitive downstream buses. Seed from
    // its declared backed-bus scope, then mark every bus whose parent is already
    // marked, so a nested bypass chain's load is counted by the outer UPS.
    let mut bypass_downstream_buses: Vec<BusId> = Vec::new();
    let mut bypass_downstream_ranges: Vec<std::ops::Range<usize>> =
        Vec::with_capacity(equipment.len());
    for idx in 0..equipment.len() {
        let start = bypass_downstream_buses.len();
        if equipment[idx].bypass_mode() {
            let mut marked = vec![false; buses.len()];
            match scopes[idx].as_deref() {
                Some(scope) => {
                    for bus in scope {
                        if let Ok(pos) = buses.binary_search(bus) {
                            marked[pos] = true;
                        }
                    }
                }
                None => {
                    if let Ok(pos) = buses.binary_search(&equipment[idx].electrical_bus_id()) {
                        marked[pos] = true;
                    }
                }
            }
            for &bus in &bus_depth_order {
                let pos = buses.binary_search(&bus).unwrap_or(0);
                if let Some(parent) = parents[pos]
                    && let Ok(parent_pos) = buses.binary_search(&parent)
                    && marked[parent_pos]
                {
                    marked[pos] = true;
                }
            }
            for (pos, &bus) in buses.iter().enumerate() {
                if marked[pos] {
                    bypass_downstream_buses.push(bus);
                }
            }
        }
        bypass_downstream_ranges.push(start..bypass_downstream_buses.len());
    }

    // Bottom-up storage order: every equipment, deepest bus first. A source
    // is ordered by the deepest output bus it feeds, so a downstream bypass
    // UPS steps before the upstream source that serves it.
    let depth_by_equipment: Vec<u16> = (0..equipment.len())
        .map(|idx| {
            let bus = output_buses[idx].unwrap_or_else(|| equipment[idx].electrical_bus_id());
            buses.binary_search(&bus).ok().map_or(0, |pos| depths[pos])
        })
        .collect();
    let mut bottom_up: Vec<usize> = (0..equipment.len()).collect();
    bottom_up.sort_by(|&a, &b| {
        depth_by_equipment[b]
            .cmp(&depth_by_equipment[a])
            .then(a.cmp(&b))
    });

    Ok(BusTopologyBuild {
        topology: BusTopology {
            buses,
            nodes,
            main_sources,
            output_buses,
            components,
            bypass_downstream_buses,
            bypass_downstream_ranges,
            bus_depth_order,
            bottom_up,
        },
        empty_backed_bus_warnings,
        warned_empty_backed_buses,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energization_sources_terminates_on_malformed_bypass_cycle() {
        let topology = BusTopology {
            buses: vec![BusId::MAIN, BusId(1)],
            nodes: vec![
                BusNode {
                    bus_id: BusId::MAIN,
                    backing_source: None,
                    bypass_input: None,
                    own_component: BusId::MAIN,
                },
                BusNode {
                    bus_id: BusId(1),
                    backing_source: Some(0),
                    bypass_input: Some(BusId(1)),
                    own_component: BusId(1),
                },
            ],
            ..BusTopology::default()
        };

        let sources = topology.energization_sources(&[EquipmentId(7)]);
        assert_eq!(
            sources,
            vec![(BusId::MAIN, vec![]), (BusId(1), vec![EquipmentId(7)])]
        );
    }
}
