//! Shared multi-zone ventilation fan roster invariants and physics derivation.
//!
//! Construction assembly and live equipment add/replace both feed resolved
//! fans through [`validate_fan_roster`], so the duplicate-zone, shared-physics,
//! and single-heat-recovery rules cannot drift between the two entrances.

use std::collections::BTreeMap;

use hares_equipment::{Equipment, VentilationConfig, VentilationRosterPhysics};
use hares_types::{HaresError, Result, ZoneId};
use serde_json::{Map, Value};

use hares_envelope::ThermalSolverConfig;

/// The one fan's roster identity and solver-wide ventilation physics.
pub(super) type FanRosterEntry = (String, ZoneId, VentilationRosterPhysics);

/// The live fan identity, zone, shared physics, and last effective flow used
/// to detect roster changes and reconcile the envelope at the same commit.
pub(super) type FanRosterSignature = Vec<(String, ZoneId, VentilationRosterPhysics, f64)>;

/// Validate the complete multi-zone fan roster: at most one fan per zone,
/// one shared balance/direction/recovery configuration, and at most one
/// heat-recovery fan because bypass and defrost effectiveness is solver-wide.
pub(super) fn validate_fan_roster(entries: &[FanRosterEntry]) -> Result<()> {
    let mut zones = BTreeMap::new();
    let mut shared_physics = None;
    let mut heat_recovery_fan: Option<&str> = None;
    for (equipment_name, zone, physics) in entries {
        if let Some(previous) = zones.insert(*zone, equipment_name.as_str()) {
            return Err(HaresError::Dwelling(format!(
                "ventilation fans '{previous}' and '{equipment_name}' both target zone {}; at most one fan per zone is supported",
                zone.0
            )));
        }
        if let Some(expected) = shared_physics
            && expected != *physics
        {
            return Err(HaresError::Dwelling(format!(
                "multi-zone ventilation fans must share one balanced, direction, and recovery configuration; equipment '{equipment_name}' differs from the preceding fan"
            )));
        }
        shared_physics = Some(*physics);
        if has_heat_recovery(*physics) {
            if let Some(previous) = heat_recovery_fan {
                return Err(HaresError::Dwelling(format!(
                    "multi-zone ventilation supports at most one heat-recovery fan because bypass and defrost effectiveness is solver-wide; '{previous}' and '{equipment_name}' both declare recovery"
                )));
            }
            heat_recovery_fan = Some(equipment_name.as_str());
        }
    }
    Ok(())
}

pub(super) fn signature(
    equipment: &[&dyn Equipment],
    primary_zone: ZoneId,
    multi_zone: bool,
) -> FanRosterSignature {
    equipment
        .iter()
        .filter_map(|equipment| {
            let physics = equipment.ventilation_roster_physics()?;
            let flow = equipment.effective_ventilation_flow_m3_s()?;
            let descriptor = equipment.descriptor();
            Some((
                descriptor.name.clone(),
                descriptor.zone.unwrap_or(primary_zone),
                physics,
                flow,
            ))
        })
        .take(if multi_zone { usize::MAX } else { 1 })
        .collect()
}

/// Apply a preflighted live fan roster to the envelope. No fan leaves no
/// equipment-driven flow or recovery behind; a surviving roster supplies its
/// shared physics and each fan's last effective flow.
pub(super) fn apply_signature(
    solver: &mut hares_envelope::ThermalSolver,
    signature: &FanRosterSignature,
    primary_zone: ZoneId,
) -> Result<()> {
    let physics = signature.first().map_or_else(
        || baseline_physics(solver.config()),
        |(_, _, physics, _)| *physics,
    );
    let mut primary_flow = 0.0;
    let mut zone_flows = BTreeMap::new();
    for (_, zone, _, flow) in signature {
        if *zone == primary_zone {
            primary_flow = *flow;
        } else {
            zone_flows.insert(*zone, *flow);
        }
    }
    solver
        .replace_ventilation_roster(
            physics.balanced,
            physics.direction,
            physics.sensible_recovery_efficiency,
            physics.latent_recovery_efficiency,
            primary_flow,
            &zone_flows,
        )
        .map_err(|err| HaresError::Envelope(err.to_string()))
}

/// The fan-free mechanical-ventilation baseline construction installs: a
/// balanced zero-flow default unless a nonzero ventilation schedule supplies
/// its own flow without a declared direction.
fn baseline_physics(config: &ThermalSolverConfig) -> VentilationRosterPhysics {
    let scheduled_nonzero = config
        .ventilation
        .flow_models
        .iter()
        .any(|model| model.flow_m3_s > 0.0);
    VentilationRosterPhysics {
        balanced: false,
        direction: if scheduled_nonzero {
            hares_physics::duct_model::MechanicalVentilationDirection::Unknown
        } else {
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced
        },
        sensible_recovery_efficiency: 0.0,
        latent_recovery_efficiency: 0.0,
    }
}

pub(super) fn has_heat_recovery(physics: VentilationRosterPhysics) -> bool {
    physics.balanced
        && (physics.sensible_recovery_efficiency > 0.0 || physics.latent_recovery_efficiency > 0.0)
}

pub(super) fn from_config(config: &ThermalSolverConfig) -> VentilationRosterPhysics {
    VentilationRosterPhysics {
        balanced: config.ventilation.balanced,
        direction: config.ventilation.mechanical_direction,
        sensible_recovery_efficiency: config.ventilation.sensible_recovery_efficiency,
        latent_recovery_efficiency: config.ventilation.latent_recovery_efficiency,
    }
}

pub(super) fn from_typed(config: &VentilationConfig) -> VentilationRosterPhysics {
    config.roster_physics()
}

pub(super) fn from_raw(
    params: &Map<String, Value>,
    baseline: VentilationRosterPhysics,
) -> VentilationRosterPhysics {
    let balanced = params.get("balanced").and_then(Value::as_bool);
    let ventilation_type = params.get("ventilation_type").and_then(Value::as_str);
    VentilationRosterPhysics {
        balanced: balanced.unwrap_or(baseline.balanced),
        direction: if balanced.is_none() && ventilation_type.is_none() {
            hares_physics::duct_model::MechanicalVentilationDirection::Unknown
        } else {
            VentilationConfig::resolve_mechanical_direction(balanced, ventilation_type)
        },
        sensible_recovery_efficiency: params
            .get("sensible_effectiveness")
            .and_then(Value::as_f64)
            .unwrap_or(baseline.sensible_recovery_efficiency),
        latent_recovery_efficiency: params
            .get("latent_effectiveness")
            .and_then(Value::as_f64)
            .unwrap_or(baseline.latent_recovery_efficiency),
    }
}

pub(super) fn apply(physics: VentilationRosterPhysics, config: &mut ThermalSolverConfig) {
    config.ventilation.balanced = physics.balanced;
    config.ventilation.mechanical_direction = physics.direction;
    config.ventilation.sensible_recovery_efficiency = physics.sensible_recovery_efficiency;
    config.ventilation.latent_recovery_efficiency = physics.latent_recovery_efficiency;
}
