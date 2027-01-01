//! Per-equipment step scopes and validation metadata.
//!
//! The per-equipment enforcement block in `step_equipment_observed` needs two
//! facts about every live equipment on every step: which port slots a scoped
//! equipment can touch, and which HVAC thermal validations apply. Both derive
//! from the equipment's own declarations, capabilities, end use, and zone
//! bindings against the live port layout, so they are computed once when the
//! roster or layout changes and cached index-aligned with `equipment`.

use hares_equipment::{Equipment, EquipmentZoneBindings};
use hares_types::{EndUse, EquipmentDescriptor, HaresError, PortSlotScope, PortSlots, ZoneId};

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

/// The cached per-equipment step metadata, index-aligned with `equipment`.
pub(super) struct EquipmentStepCache {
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
