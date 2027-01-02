//! Per-equipment step scopes and validation metadata.
//!
//! The per-equipment enforcement block in `step_equipment_observed` needs two
//! facts about every live equipment on every step: which port slots a scoped
//! equipment can touch, and which HVAC thermal validations apply. Both derive
//! from the equipment's own declarations, capabilities, end use, and zone
//! bindings against the live port layout, so they are computed once when the
//! roster or layout changes and cached index-aligned with `equipment`.

use hares_equipment::{Equipment, EquipmentZoneBindings};
use hares_types::{
    CoreCapabilities, EndUse, EquipmentDescriptor, HaresError, PortDeclaration, PortSlotScope,
    PortSlots, ZoneId,
};

use super::Dwelling;

/// Which HVAC aggregate thermal validation an equipment's step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HvacThermalCheck {
    /// Full-table validation for an equipment that did not opt into a
    /// declared-port scope.
    FullTable,
    /// Index-scoped validation over the equipment's resolved
    /// [`PortSlotScope::thermal_indices`].
    Scoped,
}

/// One zone's cached slot in a multi-zone HVAC unit's per-zone check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PerZoneThermalSlot {
    pub(super) zone: ZoneId,
    pub(super) thermal_index: Option<usize>,
}

/// Maximum declarations captured inline in a step cache. Equipment with more
/// declarations falls back to always rebuilding on checkpoint restore, which is
/// fail-closed and keeps cache construction allocation-free.
const MAX_INLINE_CACHED_DECLARATIONS: usize = 8;
const EMPTY_PORT_DECLARATION: PortDeclaration = PortDeclaration::electrical();

/// Maximum zone bindings captured inline in a step cache, with the same
/// fail-closed overflow policy as declarations.
const MAX_INLINE_CACHED_BINDING_ZONES: usize = 8;

/// Owned, allocation-free snapshot of an equipment's port declarations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedDeclarations {
    Inline {
        len: usize,
        entries: [PortDeclaration; MAX_INLINE_CACHED_DECLARATIONS],
    },
    Overflow,
}

impl CachedDeclarations {
    fn capture(declarations: &[PortDeclaration]) -> Self {
        if declarations.len() > MAX_INLINE_CACHED_DECLARATIONS {
            return Self::Overflow;
        }
        let mut entries = [EMPTY_PORT_DECLARATION; MAX_INLINE_CACHED_DECLARATIONS];
        entries[..declarations.len()].copy_from_slice(declarations);
        Self::Inline {
            len: declarations.len(),
            entries,
        }
    }

    fn matches(&self, declarations: &[PortDeclaration]) -> bool {
        match self {
            Self::Inline { len, entries } => &entries[..*len] == declarations,
            Self::Overflow => false,
        }
    }
}

/// Owned, allocation-free snapshot of an equipment's zone bindings. The
/// common no-zone and single-zone shapes store no collection; multi-zone units
/// keep their exact ordered list inline up to the capacity, and overflow
/// rebuilds fail-closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedZoneBindings {
    None,
    Single(ZoneId),
    InlineMany {
        len: usize,
        zones: [ZoneId; MAX_INLINE_CACHED_BINDING_ZONES],
    },
    Overflow,
}

impl CachedZoneBindings {
    fn capture(bindings: EquipmentZoneBindings<'_>) -> Self {
        match bindings {
            EquipmentZoneBindings::None => Self::None,
            EquipmentZoneBindings::Single(zone) => Self::Single(zone),
            EquipmentZoneBindings::Many(zones) => {
                if zones.len() > MAX_INLINE_CACHED_BINDING_ZONES {
                    return Self::Overflow;
                }
                let mut entries = [ZoneId(0); MAX_INLINE_CACHED_BINDING_ZONES];
                entries[..zones.len()].copy_from_slice(zones);
                Self::InlineMany {
                    len: zones.len(),
                    zones: entries,
                }
            }
        }
    }

    fn matches(&self, bindings: EquipmentZoneBindings<'_>) -> bool {
        match (self, bindings) {
            (Self::None, EquipmentZoneBindings::None) => true,
            (Self::Single(cached), EquipmentZoneBindings::Single(live)) => *cached == live,
            (Self::InlineMany { len, zones }, EquipmentZoneBindings::Many(live)) => {
                &zones[..*len] == live
            }
            _ => false,
        }
    }
}

/// The exact equipment inputs the cached step metadata derives from, captured
/// against the layout it was built for. Comparing against the live equipment
/// detects every input change without hashing or allocating; inputs too large
/// for the inline snapshots always report a mismatch and rebuild fail-closed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EquipmentScopeInputs {
    writes_only_declared_ports: bool,
    end_use: EndUse,
    core_capabilities: CoreCapabilities,
    zone_bindings: CachedZoneBindings,
    declarations: CachedDeclarations,
}

impl EquipmentScopeInputs {
    fn capture(eq: &dyn Equipment) -> Self {
        let descriptor = eq.descriptor();
        Self {
            writes_only_declared_ports: eq.writes_only_declared_ports(),
            end_use: descriptor.end_use.clone(),
            core_capabilities: descriptor.core_capabilities,
            zone_bindings: CachedZoneBindings::capture(eq.zone_bindings()),
            declarations: CachedDeclarations::capture(eq.ports()),
        }
    }

    fn matches(&self, eq: &dyn Equipment) -> bool {
        let descriptor = eq.descriptor();
        self.writes_only_declared_ports == eq.writes_only_declared_ports()
            && self.end_use == descriptor.end_use
            && self.core_capabilities == descriptor.core_capabilities
            && self.zone_bindings.matches(eq.zone_bindings())
            && self.declarations.matches(eq.ports())
    }
}

/// The cached per-equipment step metadata, index-aligned with `equipment`.
pub(super) struct EquipmentStepCache {
    /// The exact live-equipment inputs this cache was derived from.
    inputs: EquipmentScopeInputs,
    /// `Some` for an equipment that opted into declared-port writes and whose
    /// declarations all resolved against the live layout; `None` selects the
    /// full-table snapshot, swap rollback, and full-table thermal validation.
    port_scope: Option<PortSlotScope>,
    /// `None` for non-HVAC equipment, whose thermal consistency checks are
    /// skipped entirely.
    thermal_check: Option<HvacThermalCheck>,
    /// Multi-zone HVAC bound zones and their live thermal slot indices, in
    /// `zone_bindings()` order so error precedence and diagnostics are stable.
    per_zone_thermal: Vec<PerZoneThermalSlot>,
}

impl EquipmentStepCache {
    /// The resolved declared-port scope, or `None` for the full-table path.
    pub(super) fn port_scope(&self) -> Option<&PortSlotScope> {
        self.port_scope.as_ref()
    }

    /// The HVAC aggregate thermal validation mode, `None` for non-HVAC.
    pub(super) fn thermal_check(&self) -> Option<HvacThermalCheck> {
        self.thermal_check
    }

    /// Multi-zone HVAC bound zone slots in `zone_bindings()` order.
    pub(super) fn per_zone_thermal(&self) -> &[PerZoneThermalSlot] {
        &self.per_zone_thermal
    }

    /// Whether `eq` carries the exact scope inputs (declarations, core
    /// capabilities, end use, declared-port opt-in, and bound zones) this
    /// cache was derived from.
    pub(super) fn matches_equipment(&self, eq: &dyn Equipment) -> bool {
        self.inputs.matches(eq)
    }
}

/// Builds the per-equipment step caches for `equipment`, resolved against the
/// live `layout`, in equipment-vector order.
pub(super) fn build_equipment_step_caches<'a>(
    equipment: impl Iterator<Item = &'a dyn Equipment>,
    layout: &PortSlots,
) -> Vec<EquipmentStepCache> {
    equipment
        .map(|eq| equipment_step_cache(eq, layout))
        .collect()
}

fn equipment_step_cache(eq: &dyn Equipment, layout: &PortSlots) -> EquipmentStepCache {
    let descriptor = eq.descriptor();
    let is_hvac =
        descriptor.end_use == EndUse::HVAC_HEATING || descriptor.end_use == EndUse::HVAC_COOLING;
    let bindings = eq.zone_bindings();
    let port_scope = if eq.writes_only_declared_ports() {
        let single_zone = match bindings {
            EquipmentZoneBindings::Single(zone) => Some(zone),
            _ => None,
        };
        let bound_zones: &[ZoneId] = match bindings {
            EquipmentZoneBindings::None => &[],
            EquipmentZoneBindings::Single(_) => single_zone.as_slice(),
            EquipmentZoneBindings::Many(zones) => zones,
        };
        PortSlotScope::resolve(
            layout,
            eq.ports(),
            descriptor.core_capabilities,
            &descriptor.end_use,
            bound_zones,
        )
    } else {
        None
    };
    let thermal_check = if is_hvac {
        Some(if port_scope.is_some() {
            HvacThermalCheck::Scoped
        } else {
            HvacThermalCheck::FullTable
        })
    } else {
        None
    };
    let per_zone_thermal = if is_hvac && let EquipmentZoneBindings::Many(zones) = bindings {
        zones
            .iter()
            .map(|&zone| PerZoneThermalSlot {
                zone,
                thermal_index: layout.thermal.iter().position(|acc| acc.zone == zone),
            })
            .collect()
    } else {
        Vec::new()
    };
    EquipmentStepCache {
        inputs: EquipmentScopeInputs::capture(eq),
        port_scope,
        thermal_check,
        per_zone_thermal,
    }
}

impl Dwelling {
    /// Rebuilds the cached per-equipment port scopes and validation metadata
    /// against the live equipment roster and current port-slot layout.
    pub(super) fn refresh_equipment_step_caches(&mut self) {
        self.roster.equipment_step_caches =
            build_equipment_step_caches(self.equipment.iter().map(|eq| eq.as_ref()), &self.ports);
    }
}

/// The cold diagnostic for a multi-zone HVAC per-zone thermal mismatch.
#[cold]
#[inline(never)]
pub(super) fn per_zone_thermal_consistency_error(
    descriptor: &EquipmentDescriptor,
    zone: ZoneId,
    port_total: f64,
    equip_total: f64,
    diff: f64,
    step: u64,
) -> HaresError {
    HaresError::InvalidState(format!(
        "HVAC per-zone thermal consistency at step {step} for '{}' zone {}: HVAC port \
         total {port_total:.6} W does not match equipment per-zone thermal_output_w \
         {equip_total:.6} W (diff {diff:.6} W)",
        descriptor.name, zone.0,
    ))
}
