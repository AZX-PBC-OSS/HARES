//! Stationary battery first-law continuity capture and application.
//!
//! Under `StateTransferPolicy::Preserve`, a same-capacity, same-chemistry swap
//! carries the donor's validated checkpoint bit-stably. A pack whose rated
//! capacity changed carries the donor's stored joules plus the configured
//! initial charge of the added capacity, anchored to a fresh degradation
//! state, and fails closed when the resulting SOC is non-finite or outside the
//! replacement's bounds.

use hares_types::{BatteryChemistry, CoreOutput, HaresError, Telemetry};

use crate::{Equipment, EquipmentContinuityState};

use super::degradation::{DegradationState, RainflowCounter};
use super::{Battery, BatteryCheckpoint};

/// The validated continuity state of a stationary battery.
#[derive(Clone, Debug, PartialEq)]
pub struct BatteryContinuityState {
    pub(super) rated_capacity_j: f64,
    pub(super) nominal_capacity_j: f64,
    pub(super) chemistry: BatteryChemistry,
    pub(super) checkpoint: BatteryCheckpoint,
    /// Step-published output needed to keep an active donor's checkpoint
    /// mode and its flows consistent across an identical pack swap.
    pub(super) core_output: CoreOutput,
    pub(super) telemetry: Telemetry,
}

/// Captures the battery's live checkpoint and the capacity/chemistry identity
/// that determines how a replacement applies it.
pub(super) fn capture(battery: &Battery) -> EquipmentContinuityState {
    EquipmentContinuityState::Battery(BatteryContinuityState {
        rated_capacity_j: battery.capacity_j_rated,
        nominal_capacity_j: battery.capacity_j_nominal,
        chemistry: battery.chemistry,
        checkpoint: battery.checkpoint(),
        core_output: battery.core_output.clone(),
        telemetry: battery.telemetry.clone(),
    })
}

/// Applies captured battery continuity to an initialized replacement.
pub(super) fn apply(battery: &mut Battery, state: &EquipmentContinuityState) -> crate::Result<()> {
    let EquipmentContinuityState::Battery(state) = state else {
        return Err(crate::continuity::continuity_mismatch_error(
            battery.descriptor(),
            state,
        ));
    };
    let owner = battery.descriptor.name.as_str();
    if battery.chemistry != state.chemistry {
        return Err(HaresError::Equipment(format!(
            "{owner}: battery continuity cannot cross a chemistry change from {} to {}",
            state.chemistry, battery.chemistry
        )));
    }
    if battery.capacity_j_rated == state.rated_capacity_j {
        let mut checkpoint = state.checkpoint.clone();
        checkpoint.inverter_capacity_va = checkpoint
            .inverter_capacity_va
            .max(battery.inverter_capacity_va)
            .max(battery.der_active_rating_w);
        battery.apply_checkpoint(checkpoint)?;
        // Checkpoint restore deliberately idles active modes because it does
        // not carry Battery's flows. Continuity has the donor's published
        // output, so restore the matching mode, operational channels, and
        // flows together instead of silently changing the saved checkpoint.
        // State-derived channels stay refreshed from the transferred pack.
        // A disconnected checkpoint normalizes an active mode to Standby,
        // while the donor's last published output can still carry active
        // discharge until the next step. Continuity has that output, so keep
        // the mode, telemetry, and flows on the same published state rather
        // than the normalized checkpoint-only mode.
        battery.mode = state
            .core_output
            .state
            .operating_mode
            .unwrap_or(state.checkpoint.mode);
        for key in [
            hares_types::telemetry_keys::ACTIVE_POWER_KW,
            hares_types::telemetry_keys::OHMIC_LOSS_W,
            hares_types::telemetry_keys::TERMINAL_VOLTAGE_V,
            hares_types::telemetry_keys::CURRENT_A,
            hares_types::telemetry_keys::REACTIVE_POWER_KVAR,
            hares_types::telemetry_keys::DER1547_VV_Q_PU,
            hares_types::telemetry_keys::DER1547_VW_LIMIT_PU,
        ] {
            if let Some(value) = state.telemetry.get(key) {
                battery.telemetry.set(key, value);
            }
        }
        battery.telemetry.set(
            hares_types::telemetry_keys::OPERATING_MODE,
            battery.mode.as_code(),
        );
        battery.core_output.clone_from(&state.core_output);
        return Ok(());
    }
    apply_changed_capacity(battery, state)
}

/// The capacity-changed transfer: conserve the donor's stored joules, add the
/// configured initial charge of any new capacity, and require the resulting
/// SOC to be finite and inside the replacement's bounds. The replacement gets
/// a fresh degradation anchor (nominal capacity equals rated) while keeping the
/// donor's cell temperature only when its own config did not pin one.
fn apply_changed_capacity(
    battery: &mut Battery,
    state: &BatteryContinuityState,
) -> crate::Result<()> {
    let owner = battery.descriptor.name.as_str();
    let old_nominal_j = state.nominal_capacity_j;
    let new_nominal_j = battery.capacity_j_rated;
    let stored_j = state.checkpoint.soc * old_nominal_j;
    let initial_soc = battery.configured_initial_soc.unwrap_or(0.5);
    let added_j = initial_soc * (new_nominal_j - old_nominal_j).max(0.0);
    let raw_soc = (stored_j + added_j) / new_nominal_j;
    if !raw_soc.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{owner}: battery continuity produced a non-finite SOC {raw_soc} for the \
             replacement's {new_nominal_j} J nominal capacity"
        )));
    }
    if !(battery.min_soc..=battery.max_soc).contains(&raw_soc) {
        return Err(HaresError::Equipment(format!(
            "{owner}: conserved battery SOC {raw_soc} (stored {stored_j} J + added \
             {added_j} J over {new_nominal_j} J nominal) lies outside the replacement's \
             [{}, {}] SOC bounds; refusing to clamp stored energy",
            battery.min_soc, battery.max_soc
        )));
    }

    let mut checkpoint = state.checkpoint.clone();
    checkpoint.soc = raw_soc;
    checkpoint.inverter_capacity_va = checkpoint
        .inverter_capacity_va
        .max(battery.inverter_capacity_va)
        .max(battery.der_active_rating_w);
    checkpoint.cell_temp_c = if battery.initial_cell_temp_configured {
        battery.cell_temp_c
    } else {
        state.checkpoint.cell_temp_c
    };
    let mut degradation = DegradationState::default();
    degradation.reset_day_tracking(raw_soc);
    checkpoint.degradation = degradation;
    checkpoint.rainflow = RainflowCounter::default();
    checkpoint.last_daily_update_day = battery.last_daily_update_day;
    battery.apply_checkpoint(checkpoint)
}

#[cfg(test)]
mod tests {
    use hares_types::telemetry_keys as tk;

    use super::*;
    use crate::battery::tests::{base_env, battery_config, typed_battery_config, warm_env};
    use crate::{Equipment, EquipmentConfig};

    const JOULES_PER_KILOWATT_HOUR: f64 = 3.6e6;

    fn battery(config: EquipmentConfig, env: &hares_types::EnvironmentState) -> Battery {
        let mut battery = Battery::new(config.clone());
        battery.init(&config, env).expect("battery initializes");
        battery
    }

    fn capacity_config(capacity_kilowatt_hours: f64, initial_soc: f64) -> EquipmentConfig {
        let capacity_j = capacity_kilowatt_hours * JOULES_PER_KILOWATT_HOUR;
        battery_config(&[
            (super::super::KEY_CAPACITY_J, capacity_j),
            (super::super::KEY_INITIAL_SOC, initial_soc),
        ])
    }

    #[test]
    fn same_capacity_same_chemistry_preserves_the_checkpoint_bit_stably() {
        let env = warm_env();
        let config = battery_config(&[
            (
                super::super::KEY_CAPACITY_J,
                10.0 * JOULES_PER_KILOWATT_HOUR,
            ),
            (super::super::KEY_INITIAL_SOC, 0.6),
            (super::super::KEY_INITIAL_CELL_TEMP_C, 33.5),
        ]);
        let mut donor = battery(config.clone(), &env);
        donor.soc = 0.42;
        donor.cell_temp_c = 33.5;
        donor.degradation.capacity_fade = 0.12;
        donor.degradation.reset_day_tracking(0.42);
        donor.capacity_j_nominal = donor.capacity_j_rated * (1.0 - 0.12);
        donor.capacity_j = donor.capacity_j_nominal;
        donor.rainflow.push(0.42);
        donor.rainflow.push(0.30);
        donor.power_setpoint_w = Some(1234.0);
        donor.der1547_unconfigured_excursions = 2;
        donor.der1547_unconfigured_warned = true;

        let mut replacement = battery(config, &env);
        let state = donor
            .capture_continuity_state()
            .expect("battery captures continuity state");
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve applies");

        assert_eq!(
            replacement.save_state().expect("replacement checkpoint"),
            donor.save_state().expect("donor checkpoint"),
            "same-capacity, same-chemistry preserve must restore the donor checkpoint bit-stably"
        );
        assert_eq!(
            replacement
                .stored_energy_j()
                .expect("stored energy")
                .to_bits(),
            donor.stored_energy_j().expect("stored energy").to_bits()
        );
        assert_eq!(
            replacement.telemetry().get(tk::SOC).expect("soc").to_bits(),
            0.42_f64.to_bits()
        );
        assert_eq!(
            replacement
                .telemetry()
                .get(tk::CELL_TEMP_C)
                .expect("cell temp")
                .to_bits(),
            33.5_f64.to_bits()
        );
        assert_eq!(
            replacement
                .telemetry()
                .get(tk::CYCLE_COUNT)
                .expect("cycle count")
                .to_bits(),
            donor.rainflow.total_cycles().to_bits()
        );
    }

    #[test]
    fn same_capacity_disconnect_preserves_matching_mode_and_output() {
        use std::time::Duration;

        use hares_types::{ControlSignal, ElectricPower, OperatingMode, PortSlots};

        let env = warm_env();
        let config = capacity_config(10.0, 0.5);
        let mut donor = battery(config.clone(), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -1_200.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint accepted");
        donor
            .step(&env, Duration::from_secs(900), &mut PortSlots::default())
            .expect("the donor publishes an active discharge step");
        assert_eq!(
            donor.core_output().state.operating_mode,
            Some(OperatingMode::Discharging)
        );
        assert!(matches!(
            donor.core_output().flows.electric_w,
            Some(ElectricPower::Bidirectional(power_w)) if power_w < 0.0
        ));
        donor
            .apply_control(&ControlSignal::GridConnect { connected: false })
            .expect("the caller disconnects before the next step");

        let mut replacement = battery(config, &env);
        let state = donor
            .capture_continuity_state()
            .expect("battery captures continuity state");
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve applies");

        assert_eq!(
            replacement.core_output().state.operating_mode,
            donor.core_output().state.operating_mode
        );
        assert_eq!(
            replacement.telemetry.get(tk::OPERATING_MODE),
            donor.telemetry.get(tk::OPERATING_MODE)
        );
        assert_eq!(
            replacement.telemetry.get(tk::ACTIVE_POWER_KW),
            donor.telemetry.get(tk::ACTIVE_POWER_KW)
        );
        assert_eq!(
            replacement.save_state().expect("replacement checkpoint"),
            donor.save_state().expect("donor checkpoint")
        );
    }

    #[test]
    fn degraded_pack_expansion_conserves_stored_joules_exactly() {
        let env = warm_env();
        let donor_config = capacity_config(10.0, 0.5);
        let mut donor = battery(donor_config, &env);
        donor.degradation.capacity_fade = 0.5;
        donor.capacity_j_nominal = donor.capacity_j_rated * 0.5;
        donor.soc = 0.5;
        donor.cell_temp_c = 5.0;

        let mut replacement = battery(capacity_config(15.0, 0.5), &env);
        assert_eq!(replacement.configured_initial_soc, Some(0.5));
        let state = donor.capture_continuity_state().expect("captured");
        replacement
            .apply_continuity_state(&state)
            .expect("expanded pack preserve applies");

        let new_nominal = 15.0 * JOULES_PER_KILOWATT_HOUR;
        assert_eq!(
            replacement.soc.to_bits(),
            0.5_f64.to_bits(),
            "50% degraded donor plus 50% new capacity at 50% initial SOC lands at 50%"
        );
        assert_eq!(
            replacement
                .stored_energy_j()
                .expect("stored energy")
                .to_bits(),
            (0.5 * new_nominal).to_bits(),
            "stored joules conserve on the fresh nominal capacity"
        );
        assert_eq!(
            replacement.degradation.capacity_fade_fraction().to_bits(),
            0.0_f64.to_bits(),
            "capacity change anchors a fresh degradation state"
        );
        assert_eq!(
            replacement.rainflow.total_cycles().to_bits(),
            0.0_f64.to_bits(),
            "capacity change anchors fresh rainflow counting"
        );
        assert_eq!(
            replacement.cell_temp_c.to_bits(),
            5.0_f64.to_bits(),
            "unset replacement cell temperature keeps the donor pack temperature"
        );
        assert_eq!(
            replacement
                .telemetry()
                .get(tk::CELL_TEMP_C)
                .expect("cell temp telemetry")
                .to_bits(),
            5.0_f64.to_bits()
        );
        let reported_capacity = replacement
            .resolved_parameters()
            .into_iter()
            .find(|parameter| parameter.name == "energy_capacity_j")
            .expect("battery reports its temperature-derated capacity");
        assert_eq!(
            reported_capacity.value.to_bits(),
            (new_nominal * replacement.capacity_derate_model.evaluate(5.0)).to_bits(),
            "the immediate read-back uses the preserved cell temperature"
        );
        assert_eq!(
            replacement
                .core_output()
                .state
                .soc
                .expect("core output soc")
                .get()
                .to_bits(),
            0.5_f64.to_bits()
        );
    }

    #[test]
    fn changed_capacity_keeps_a_configured_replacement_cell_temperature() {
        let env = warm_env();
        let mut donor = battery(capacity_config(10.0, 0.5), &env);
        donor.soc = 0.5;
        donor.cell_temp_c = 31.25;
        let replacement_config = battery_config(&[
            (
                super::super::KEY_CAPACITY_J,
                15.0 * JOULES_PER_KILOWATT_HOUR,
            ),
            (super::super::KEY_INITIAL_SOC, 0.5),
            (super::super::KEY_INITIAL_CELL_TEMP_C, 14.0),
        ]);
        let mut replacement = battery(replacement_config, &env);
        let state = donor.capture_continuity_state().expect("captured");
        replacement
            .apply_continuity_state(&state)
            .expect("expanded pack preserve applies");
        assert_eq!(replacement.cell_temp_c.to_bits(), 14.0_f64.to_bits());
    }

    #[test]
    fn feasible_capacity_shrink_conserves_stored_joules() {
        let env = warm_env();
        let mut donor = battery(capacity_config(10.0, 0.7), &env);
        donor.soc = 0.7;
        let mut replacement = battery(capacity_config(8.0, 0.5), &env);
        let state = donor.capture_continuity_state().expect("captured");
        replacement
            .apply_continuity_state(&state)
            .expect("feasible shrink applies");

        let expected = (0.7 * 10.0 * JOULES_PER_KILOWATT_HOUR) / (8.0 * JOULES_PER_KILOWATT_HOUR);
        assert_eq!(replacement.soc.to_bits(), expected.to_bits());
        assert_eq!(
            replacement
                .stored_energy_j()
                .expect("stored energy")
                .to_bits(),
            (0.7 * 10.0 * JOULES_PER_KILOWATT_HOUR).to_bits(),
            "a shrink never destroys stored joules while the SOC stays feasible"
        );
    }

    #[test]
    fn infeasible_capacity_shrink_fails_closed_without_mutating_the_replacement() {
        let env = warm_env();
        let mut donor = battery(capacity_config(10.0, 0.9), &env);
        donor.soc = 0.9;
        let mut replacement = battery(capacity_config(8.0, 0.5), &env);
        let before = replacement.save_state().expect("checkpoint before");
        let state = donor.capture_continuity_state().expect("captured");
        let err = replacement
            .apply_continuity_state(&state)
            .expect_err("infeasible shrink must fail closed");
        let text = err.to_string();
        assert!(
            text.contains("SOC") && text.contains("bounds") && text.contains("refusing to clamp"),
            "rejection names the conserved SOC and bounds: {text}"
        );
        assert_eq!(
            replacement.save_state().expect("checkpoint after"),
            before,
            "rejected continuity leaves the replacement untouched"
        );
    }

    #[test]
    fn low_out_of_bounds_conserved_soc_fails_closed() {
        let env = warm_env();
        let donor_config = battery_config(&[
            (
                super::super::KEY_CAPACITY_J,
                10.0 * JOULES_PER_KILOWATT_HOUR,
            ),
            (super::super::KEY_MIN_SOC, 0.05),
            (super::super::KEY_INITIAL_SOC, 0.05),
        ]);
        let mut donor = battery(donor_config, &env);
        donor.soc = 0.05;
        let replacement_config = battery_config(&[
            (
                super::super::KEY_CAPACITY_J,
                20.0 * JOULES_PER_KILOWATT_HOUR,
            ),
            (super::super::KEY_MIN_SOC, 0.15),
            (super::super::KEY_INITIAL_SOC, 0.0),
        ]);
        let mut replacement = battery(replacement_config, &env);
        let before = replacement.save_state().expect("checkpoint before");
        let state = donor.capture_continuity_state().expect("captured");
        let err = replacement
            .apply_continuity_state(&state)
            .expect_err("low out-of-bounds conserved SOC must fail closed");
        assert!(err.to_string().contains("SOC bounds"), "{err}");
        assert_eq!(replacement.save_state().expect("checkpoint after"), before);
    }

    #[test]
    fn non_finite_conserved_soc_fails_closed() {
        let env = warm_env();
        let mut donor = battery(capacity_config(10.0, 0.9), &env);
        donor.soc = 0.9;
        let mut replacement = battery(capacity_config(8.0, 0.5), &env);
        replacement.capacity_j_rated = f64::MIN_POSITIVE;
        let before = replacement.save_state().expect("checkpoint before");
        let state = donor.capture_continuity_state().expect("captured");
        let err = replacement
            .apply_continuity_state(&state)
            .expect_err("overflowing conserved SOC must fail closed");
        assert!(err.to_string().contains("non-finite"), "{err}");
        assert_eq!(replacement.save_state().expect("checkpoint after"), before);
    }

    #[test]
    fn chemistry_change_fails_closed_without_mutating_the_replacement() {
        let env = base_env();
        let donor_config = typed_battery_config(None, None);
        let donor = battery(donor_config, &env);
        let replacement_config = typed_battery_config(Some("lfp"), None);
        let mut replacement = battery(replacement_config, &env);
        let before = replacement.save_state().expect("checkpoint before");
        let state = donor.capture_continuity_state().expect("captured");
        let err = replacement
            .apply_continuity_state(&state)
            .expect_err("chemistry change must fail closed");
        assert!(err.to_string().contains("chemistry"), "{err}");
        assert_eq!(replacement.save_state().expect("checkpoint after"), before);
    }

    #[test]
    fn battery_rejects_foreign_continuity_domain() {
        let env = warm_env();
        let mut replacement = battery(capacity_config(10.0, 0.5), &env);
        let foreign = EquipmentContinuityState::WaterHeater(crate::WaterHeaterContinuityState {
            mean_tank_temp_c: 50.0,
            draw_source_state: None,
            mains_source_state: None,
            appliance_draw_source_state: None,
        });
        let err = replacement
            .apply_continuity_state(&foreign)
            .expect_err("water-heater state cannot apply to a battery");
        assert!(
            err.to_string().contains("does not support water heater"),
            "{err}"
        );
    }
}
