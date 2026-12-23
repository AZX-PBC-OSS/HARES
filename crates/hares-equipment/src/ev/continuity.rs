//! Electric vehicle first-law continuity capture and application.
//!
//! Under `StateTransferPolicy::Preserve`, an EVSE upgrade or in-kind EV swap
//! carries the donor's validated checkpoint into the initialized replacement.
//! The transfer fails closed on a chemistry change, on an infeasible SOC, or
//! when the replacement would drop the grid-code layer holding a latched DER
//! 1547 trip. The replacement's own EVSE hardware fields always come from its
//! config; only the live vehicle state transfers.

use hares_types::{BatteryChemistry, HaresError};

use crate::battery::degradation::{DegradationState, RainflowCounter};
use crate::der1547_voltage::reactive_q_source_code;
use crate::{Equipment, EquipmentContinuityState};

use super::Ev;
use super::checkpoint::EvCheckpoint;

/// The validated continuity state of an electric vehicle.
#[derive(Clone, Debug, PartialEq)]
pub struct EvContinuityState {
    pub(super) chemistry: BatteryChemistry,
    pub(super) rated_capacity_j: f64,
    /// The donor's degradation-adjusted nominal capacity [J], the divisor of
    /// its stored energy.
    pub(super) nominal_capacity_j: f64,
    pub(super) checkpoint: EvCheckpoint,
}

/// Captures the vehicle's live checkpoint and the capacity/chemistry identity
/// the replacement applies it against.
pub(super) fn capture(ev: &Ev) -> EquipmentContinuityState {
    EquipmentContinuityState::Ev(EvContinuityState {
        chemistry: ev.chemistry,
        rated_capacity_j: ev.battery_capacity_j_rated,
        nominal_capacity_j: ev.degradation_adjusted_capacity_j(),
        checkpoint: ev.checkpoint(),
    })
}

/// Applies captured EV continuity to an initialized replacement.
///
/// The checkpoint's live vehicle state transfers verbatim when the pack
/// capacity is unchanged. A changed pack capacity conserves stored energy and
/// anchors fresh degradation. The replacement's own EVSE hardware fields
/// (charging level, ratings, V2G/V2L configuration, and charger apparent
/// rating) always come from the replacement config, and a latched DER 1547
/// trip can never be removed.
pub(super) fn apply(ev: &mut Ev, state: &EquipmentContinuityState) -> crate::Result<()> {
    let EquipmentContinuityState::Ev(state) = state else {
        return Err(crate::continuity::continuity_mismatch_error(
            ev.descriptor(),
            state,
        ));
    };
    let owner = ev.descriptor.name.as_str();
    if ev.chemistry != state.chemistry {
        return Err(HaresError::Equipment(format!(
            "{owner}: EV continuity cannot cross a chemistry change from {} to {}",
            state.chemistry, ev.chemistry
        )));
    }
    let mut checkpoint = state.checkpoint.clone();
    if state.rated_capacity_j != ev.battery_capacity_j_rated {
        let stored_j = state.checkpoint.soc * state.nominal_capacity_j;
        let new_nominal_j = ev.battery_capacity_j_rated;
        let raw_soc = stored_j / new_nominal_j;
        if !raw_soc.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{owner}: conserved EV SOC {raw_soc} from {stored_j} J over the replacement's \
                 {new_nominal_j} J nominal capacity is not finite; refusing to clamp stored energy"
            )));
        }
        if !(0.0..=1.0).contains(&raw_soc) {
            return Err(HaresError::Equipment(format!(
                "{owner}: conserved EV SOC {raw_soc} from {stored_j} J over the replacement's \
                 {new_nominal_j} J nominal capacity lies outside the replacement's [0, 1] \
                 SOC bounds; refusing to clamp stored energy"
            )));
        }
        checkpoint.soc = raw_soc;
        let mut degradation = DegradationState::default();
        degradation.reset_day_tracking(raw_soc);
        checkpoint.degradation = degradation;
        checkpoint.rainflow = RainflowCounter::default();
        checkpoint.last_daily_update_day = ev.last_daily_update_day;
    }
    validate_soc_bounds(owner, &checkpoint)?;

    let donor_tripped = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.state.tripped);
    if donor_tripped && ev.der1547.is_none() {
        return Err(HaresError::Equipment(format!(
            "{owner}: EV continuity cannot remove a latched der_1547 trip: the \
             inverter is tripped and the replacement does not configure the der_1547 \
             layer that holds it"
        )));
    }

    // New EVSE hardware comes from the replacement config; only the live
    // vehicle state transfers. Keep the replacement's configured DER layer
    // when the donor carried none, and keep the donor's run state when both
    // configure the layer.
    checkpoint.charger_capacity_va = ev.charger_capacity_va;
    checkpoint.v2l_enabled = ev.v2l_enabled;
    checkpoint.v2l_soc_reserve = ev.v2l_soc_reserve;
    checkpoint.v2l_max_discharge_w = ev.v2l_max_discharge_w;
    checkpoint.v2g_enabled = ev.v2g_enabled;
    checkpoint.v2g_soc_reserve = ev.v2g_soc_reserve;
    checkpoint.v2g_max_discharge_w = ev.v2g_max_discharge_w;
    let donor_volt_var = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.settings.to_settings().volt_var.is_some());
    checkpoint.der1547 = match (checkpoint.der1547, ev.der1547.as_ref()) {
        (Some(snapshot), Some(_)) => Some(snapshot),
        (Some(_), None) => None,
        (None, Some(controller)) => Some(controller.snapshot()),
        (None, None) => None,
    };
    let replacement_volt_var = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.settings.to_settings().volt_var.is_some());
    if checkpoint.reactive_online && donor_volt_var != replacement_volt_var {
        // Match a live DER reconfiguration: adding or removing the Volt-VAR
        // authority refreshes the source published by the surviving mode.
        checkpoint.q_source = reactive_q_source_code(
            checkpoint.reactive_mode,
            checkpoint.q_setpoint_source,
            checkpoint.power_factor,
            replacement_volt_var,
        );
    }
    ev.apply_checkpoint(checkpoint)
}

/// Validates every SOC field carried by the checkpoint before it is applied:
/// finite, inside `[0, 1]`, and with each optional window ordered.
fn validate_soc_bounds(owner: &str, checkpoint: &EvCheckpoint) -> crate::Result<()> {
    if !checkpoint.soc.is_finite() || !(0.0..=1.0).contains(&checkpoint.soc) {
        return Err(HaresError::Equipment(format!(
            "{owner}: EV continuity SOC {} is not finite and within the [0, 1] SOC bounds",
            checkpoint.soc
        )));
    }
    for (label, bound) in [
        ("power_setpoint_min_soc", checkpoint.power_setpoint_min_soc),
        ("power_setpoint_max_soc", checkpoint.power_setpoint_max_soc),
        ("soc_target_min", checkpoint.soc_target_min),
        ("soc_target_max", checkpoint.soc_target_max),
    ] {
        if let Some(value) = bound
            && (!value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV continuity {label} {value} is not finite and within [0, 1]"
            )));
        }
    }
    for (pair, min, max) in [
        (
            "power setpoint",
            checkpoint.power_setpoint_min_soc,
            checkpoint.power_setpoint_max_soc,
        ),
        (
            "SOC target",
            checkpoint.soc_target_min,
            checkpoint.soc_target_max,
        ),
    ] {
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV continuity {pair} SOC bounds are infeasible: min_soc {min} \
                 exceeds max_soc {max}"
            )));
        }
    }
    Ok(())
}
