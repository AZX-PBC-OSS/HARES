//! Stationary battery first-law continuity capture and application.
//!
//! Under `StateTransferPolicy::Preserve`, a same-capacity, same-chemistry swap
//! carries the donor's validated checkpoint bit-stably when the hardware
//! and DER configuration also match; otherwise the replacement's configured
//! connection limits, inverter rating, and DER profile/rating reconcile those
//! fields explicitly. The donor or conserved SOC must be finite and inside the
//! replacement's `[min_soc, max_soc]` window in both capacity branches. A pack
//! whose rated capacity changed carries the donor's stored joules plus the
//! configured initial charge of the added capacity, anchored to a fresh
//! degradation state, and fails closed when the resulting SOC is non-finite or
//! outside the replacement's bounds.

use hares_types::{BatteryChemistry, CoreOutput, HaresError, Telemetry};

use crate::der1547_voltage::reactive_q_source_code;
use crate::{Equipment, EquipmentContinuityState};

use super::degradation::{DegradationState, RainflowCounter};
use super::{Battery, BatteryCheckpoint, BatteryConfig};

/// The validated continuity state of a stationary battery.
#[derive(Clone, Debug, PartialEq)]
pub struct BatteryContinuityState {
    pub(super) rated_capacity_j: f64,
    pub(super) nominal_capacity_j: f64,
    pub(super) chemistry: BatteryChemistry,
    pub(super) checkpoint: BatteryCheckpoint,
    /// Typed donor configuration used to prove that published output belongs
    /// to the replacement's hardware and topology.
    pub(super) hardware_config: Option<Box<BatteryConfig>>,
    /// The donor DER controller's live rating, which is not serialized in the
    /// controller snapshot but is needed to reconcile its run state onto a
    /// differently rated replacement.
    pub(super) der_rating: Option<crate::der1547::DerRating>,
    /// Step-published output needed to keep an active donor's checkpoint
    /// mode and its flows consistent across an identical pack swap.
    pub(super) core_output: CoreOutput,
    /// Published channels, boxed to keep the continuity enum compact.
    pub(super) telemetry: Box<Telemetry>,
}

/// Captures the battery's live checkpoint and the capacity/chemistry identity
/// that determines how a replacement applies it.
pub(super) fn capture(battery: &Battery) -> EquipmentContinuityState {
    EquipmentContinuityState::Battery(BatteryContinuityState {
        rated_capacity_j: battery.capacity_j_rated,
        nominal_capacity_j: battery.capacity_j_nominal,
        chemistry: battery.chemistry,
        checkpoint: battery.checkpoint(),
        hardware_config: battery.hardware_config.clone().map(Box::new),
        der_rating: battery
            .der1547
            .as_ref()
            .map(|controller| controller.rating()),
        core_output: battery.core_output.clone(),
        telemetry: Box::new(battery.telemetry.clone()),
    })
}

/// Whether the donor's published output can describe the replacement.
/// Replacement identity and preserved initial/live control fields do not
/// affect that judgement; the independently reconciled ratings
/// (`power_factor`, `inverter_capacity_va`, `der_1547`) participate separately.
/// Every other typed field participates, so newly added
/// hardware or topology fields fail closed by default instead of silently
/// joining an incomplete compatibility checklist.
fn output_hardware_config_matches(donor: &BatteryConfig, replacement: &BatteryConfig) -> bool {
    let mut donor = donor.clone();
    let mut replacement = replacement.clone();
    for config in [&mut donor, &mut replacement] {
        config.equipment_id = None;
        config.initial_soc = None;
        config.initial_cell_temp_c = None;
        config.power_factor = None;
        config.inverter_capacity_va = None;
        config.der_1547 = None;
    }
    donor == replacement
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
        validate_replacement_soc(owner, battery, state.checkpoint.soc, "donor battery SOC")?;
        let mut checkpoint = state.checkpoint.clone();
        let der_layer_unchanged = match (&state.checkpoint.der1547, &battery.der1547) {
            (Some(donor), Some(replacement)) => {
                donor.settings.to_settings() == *replacement.settings()
            }
            (None, None) => true,
            _ => false,
        };
        let reconciled =
            reconcile_replacement_hardware(battery, state.der_rating, &mut checkpoint)?;
        battery.apply_checkpoint(checkpoint)?;
        let output_hardware_unchanged = reconciled.inverter_unchanged
            && reconciled.power_factor_unchanged
            && der_layer_unchanged
            && match (
                state.hardware_config.as_deref(),
                battery.hardware_config.as_ref(),
            ) {
                (Some(donor), Some(replacement)) => {
                    output_hardware_config_matches(donor, replacement)
                }
                _ => false,
            };
        if output_hardware_unchanged {
            // The donor's published output belongs to the same hardware, so
            // restore its matching mode, operational channels, and flows
            // together. A hardware change instead keeps the
            // checkpoint-idle transient output and recomputes it on the next
            // step under the replacement's configuration.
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
            ] {
                if let Some(value) = state.telemetry.get(key) {
                    battery.telemetry.set(key, value);
                }
            }
            battery.core_output.clone_from(&state.core_output);
        }
        // Restore DER responses only alongside the donor output they produced
        // and while the layer and both per-unit ratings are unchanged.
        if output_hardware_unchanged && reconciled.der_carried_with_same_inverter {
            for key in [
                hares_types::telemetry_keys::DER1547_VV_Q_PU,
                hares_types::telemetry_keys::DER1547_VW_LIMIT_PU,
            ] {
                if let Some(value) = state.telemetry.get(key) {
                    battery.telemetry.set(key, value);
                }
            }
        }
        battery.telemetry.set(
            hares_types::telemetry_keys::OPERATING_MODE,
            battery.mode.as_code(),
        );
        return Ok(());
    }
    apply_changed_capacity(battery, state)
}

/// Validates a battery SOC against the replacement's finite
/// `[min_soc, max_soc]` window before any continuity mutation.
fn validate_replacement_soc(
    owner: &str,
    battery: &Battery,
    soc: f64,
    context: &str,
) -> crate::Result<()> {
    if !soc.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{owner}: {context} is a non-finite SOC {soc}; refusing to clamp stored energy"
        )));
    }
    if !(battery.min_soc..=battery.max_soc).contains(&soc) {
        return Err(HaresError::Equipment(format!(
            "{owner}: {context} {soc} lies outside the replacement's [{}, {}] SOC bounds; \
             refusing to clamp stored energy",
            battery.min_soc, battery.max_soc
        )));
    }
    Ok(())
}

/// The reconciliation decisions that gate output and DER response restore.
struct HardwareReconciliation {
    inverter_unchanged: bool,
    power_factor_unchanged: bool,
    /// Both DER layers are present and the inverter rating is unchanged; the
    /// caller separately gates DER profile equality with `der_layer_unchanged`.
    der_carried_with_same_inverter: bool,
}

/// Reconciles the donor's connection limits, effective power factor, DER 1547
/// layer, and inverter apparent-power rating against the replacement hardware,
/// mirroring the EV continuity contract.
///
/// The replacement's configured connection limits, baseline power factor, and
/// inverter rating always win when the checkpoint carries no live
/// `PowerFactorSetpoint` override; a replacement with a DER layer keeps its own
/// configured profile and rating when the donor had one (or installs its
/// controller when the donor had none), and a latched donor trip can never be
/// dropped. Returns whether the inverter rating and effective power-factor
/// authority are unchanged, plus `der_carried_with_same_inverter`, which is
/// true when both DER layers are present and the inverter rating is unchanged.
/// The caller still gates DER profile equality with `der_layer_unchanged`
/// before combining these with the typed hardware/topology configuration to
/// restore transient output or normalized DER telemetry.
fn reconcile_replacement_hardware(
    battery: &Battery,
    donor_der_rating: Option<crate::der1547::DerRating>,
    checkpoint: &mut BatteryCheckpoint,
) -> crate::Result<HardwareReconciliation> {
    let owner = battery.descriptor.name.as_str();
    let donor_tripped = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.state.tripped);
    if donor_tripped && battery.der1547.is_none() {
        return Err(HaresError::Equipment(format!(
            "{owner}: battery continuity cannot remove a latched der_1547 trip: the \
             inverter is tripped and the replacement does not configure the der_1547 \
             layer that holds it"
        )));
    }
    checkpoint.import_limit_w = battery.import_limit_w;
    checkpoint.export_limit_w = battery.export_limit_w;
    let inverter_unchanged = checkpoint.inverter_capacity_va == battery.inverter_capacity_va;
    checkpoint.inverter_capacity_va = battery.inverter_capacity_va;
    let donor_power_factor = checkpoint.power_factor;
    if checkpoint.reactive_mode != crate::ReactiveControlMode::PowerFactor {
        checkpoint.power_factor = battery.baseline_power_factor;
    }
    let power_factor_unchanged = donor_power_factor == checkpoint.power_factor;
    let donor_volt_var = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.settings.to_settings().volt_var.is_some());
    let der_carried_with_same_inverter =
        inverter_unchanged && checkpoint.der1547.is_some() && battery.der1547.is_some();
    checkpoint.der1547 = match (checkpoint.der1547.take(), battery.der1547.as_ref()) {
        (Some(snapshot), Some(controller)) => {
            Some(controller.reconcile_snapshot(snapshot, donor_der_rating, owner)?)
        }
        (Some(_), None) => None,
        (None, Some(controller)) => Some(controller.snapshot()),
        (None, None) => None,
    };
    let replacement_volt_var = checkpoint
        .der1547
        .as_ref()
        .is_some_and(|snapshot| snapshot.settings.to_settings().volt_var.is_some());
    if checkpoint.reactive_online
        && (donor_volt_var != replacement_volt_var || !power_factor_unchanged)
    {
        // Match a live DER reconfiguration: adding or removing the Volt-VAR
        // authority, or adopting the replacement's configured power factor,
        // refreshes the source published by the surviving mode.
        checkpoint.q_source = reactive_q_source_code(
            checkpoint.reactive_mode,
            checkpoint.q_setpoint_source,
            checkpoint.power_factor,
            replacement_volt_var,
        );
    }
    Ok(HardwareReconciliation {
        inverter_unchanged,
        power_factor_unchanged,
        der_carried_with_same_inverter,
    })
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
    let context = format!(
        "battery continuity SOC from stored {stored_j} J + added {added_j} J over \
         {new_nominal_j} J nominal"
    );
    validate_replacement_soc(owner, battery, raw_soc, &context)?;

    let mut checkpoint = state.checkpoint.clone();
    checkpoint.soc = raw_soc;
    reconcile_replacement_hardware(battery, state.der_rating, &mut checkpoint)?;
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
    use std::time::Duration;

    use hares_types::telemetry_keys as tk;
    use hares_types::{ControlSignal, EnvironmentState, PortSlots};

    use super::*;
    use crate::battery::tests::{
        base_env, battery_config, env_with_pv_surface, hybrid_dc_pv, typed_battery_config, warm_env,
    };
    use crate::{Equipment, EquipmentConfig};

    const JOULES_PER_KILOWATT_HOUR: f64 = 3.6e6;

    fn der1547_settings(volt_var: bool) -> crate::der1547::Der1547Settings {
        crate::der1547::Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatII),
            grid_code: None,
            overrides: None,
            volt_var: volt_var.then(Default::default),
            volt_watt: None,
            priority: None,
        }
    }

    fn continuity_config(
        capacity_kwh: f64,
        der_1547: Option<crate::der1547::Der1547Settings>,
        inverter_capacity_va: Option<f64>,
        power_factor: Option<f64>,
    ) -> EquipmentConfig {
        let mut cfg: crate::BatteryConfig = serde_json::from_value(serde_json::json!({
            "capacity_j": capacity_kwh * JOULES_PER_KILOWATT_HOUR,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "initial_soc": 0.5,
            "standby_power_w": 10.0,
        }))
        .expect("BatteryConfig");
        cfg.der_1547 = der_1547;
        cfg.inverter_capacity_va = inverter_capacity_va;
        cfg.power_factor = power_factor;
        EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), cfg)
            .expect("typed battery config")
    }

    fn with_power_ratings(
        config: EquipmentConfig,
        max_charge_w: f64,
        max_discharge_w: f64,
    ) -> EquipmentConfig {
        let mut typed = config
            .typed::<crate::BatteryConfig>()
            .expect("BatteryConfig");
        typed.max_charge_w = max_charge_w;
        typed.max_discharge_w = max_discharge_w;
        EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), typed)
            .expect("typed battery config")
    }

    fn hybrid_continuity_config(
        dc_pv: &crate::pv::config::DcPvConfig,
        inverter_ac_limit_w: f64,
    ) -> EquipmentConfig {
        let mut typed = continuity_config(10.0, None, Some(8000.0), None)
            .typed::<crate::BatteryConfig>()
            .expect("BatteryConfig");
        typed.dc_pv = Some(dc_pv.clone());
        typed.inverter_ac_limit_w = Some(inverter_ac_limit_w);
        EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), typed)
            .expect("typed hybrid battery config")
    }

    fn step_battery(battery: &mut Battery, env: &EnvironmentState, voltage_pu: f64, dt_s: u64) {
        let mut stepped = env.clone();
        stepped.grid.voltage_pu = voltage_pu;
        let mut ports = PortSlots::default();
        battery
            .step(&stepped, Duration::from_secs(dt_s), &mut ports)
            .expect("battery steps");
    }

    fn tripped_donor(env: &EnvironmentState) -> Battery {
        let mut donor = battery(
            continuity_config(10.0, Some(der1547_settings(false)), None, None),
            env,
        );
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint");
        step_battery(&mut donor, env, 1.0, 60);
        step_battery(&mut donor, env, 0.6, 60);
        assert_eq!(
            donor.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the sustained sag trips the DER 1547 layer"
        );
        donor
    }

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

    #[test]
    fn preserve_keeps_replacements_configured_der_1547_layer() {
        let env = base_env();
        let donor_cfg = typed_battery_config(None, None);
        let donor = battery(donor_cfg, &env);
        assert!(
            donor.resolved_der().is_none(),
            "precondition: donor configures no DER 1547 layer"
        );

        let mut replacement = battery(
            continuity_config(10.0, Some(der1547_settings(false)), None, None),
            &env,
        );
        assert!(
            replacement.resolved_der().is_some(),
            "precondition: replacement init built its configured DER 1547 layer"
        );

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity same-chemistry preserve applies");

        assert!(
            replacement.resolved_der().is_some(),
            "the replacement's configured DER 1547 layer must survive a Preserve swap"
        );
    }

    #[test]
    fn latched_der_1547_trip_cannot_be_removed_by_a_battery_replacement() {
        let env = base_env();
        let donor = tripped_donor(&env);
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");

        let mut dropping = battery(continuity_config(10.0, None, None, None), &env);
        let before = dropping.save_state().expect("checkpoint before");
        let err = dropping
            .apply_continuity_state(&state)
            .expect_err("dropping the tripped DER layer fails closed");
        let text = err.to_string();
        assert!(
            text.contains("der_1547") && text.contains("tripped"),
            "rejection names the latched DER layer: {text}"
        );
        assert_eq!(dropping.save_state().expect("checkpoint after"), before);

        let mut retaining = battery(
            continuity_config(10.0, Some(der1547_settings(false)), None, None),
            &env,
        );
        retaining
            .apply_continuity_state(&state)
            .expect("a replacement that keeps the DER layer preserves the trip");
        assert_eq!(
            retaining.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the latched trip survives the replacement"
        );
    }

    #[test]
    fn untripped_der_layer_can_be_dropped_after_reactive_operation() {
        let env = base_env();
        let mut donor = battery(
            continuity_config(10.0, Some(der1547_settings(true)), None, None),
            &env,
        );
        step_battery(&mut donor, &env, 0.9, 60);
        assert_eq!(
            donor.telemetry().get(tk::Q_SOURCE),
            Some(4.0),
            "precondition: the donor stepped with its Volt-VAR authority online"
        );
        let donor_vv_q = donor.telemetry().get(tk::DER1547_VV_Q_PU);

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(continuity_config(10.0, None, None, None), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("an untripped DER layer can be dropped after reactive operation");

        assert!(replacement.resolved_der().is_none());
        assert_eq!(
            replacement.telemetry().get(tk::Q_SOURCE),
            Some(0.0),
            "removing Volt-VAR restores the unity-power-factor source"
        );
        assert!(
            donor_vv_q != Some(0.0),
            "precondition: donor Volt-VAR telemetry was live"
        );
        assert_eq!(
            replacement.telemetry().get(tk::DER1547_VV_Q_PU),
            Some(0.0),
            "dropping the DER layer must not keep the donor's Volt-VAR telemetry"
        );
    }

    #[test]
    fn volt_var_layer_can_be_added_after_reactive_operation() {
        let env = base_env();
        let mut donor = battery(continuity_config(10.0, None, None, Some(0.9)), &env);
        step_battery(&mut donor, &env, 1.0, 60);
        assert_eq!(donor.telemetry().get(tk::Q_SOURCE), Some(2.0));

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(
            continuity_config(10.0, Some(der1547_settings(true)), None, None),
            &env,
        );
        replacement
            .apply_continuity_state(&state)
            .expect("a replacement can add an untripped Volt-VAR layer");
        assert!(replacement.resolved_der().is_some());
        assert_eq!(replacement.telemetry().get(tk::Q_SOURCE), Some(4.0));
    }

    #[test]
    fn same_capacity_preserve_adopts_the_replacements_inverter_rating() {
        let env = base_env();
        let donor = battery(continuity_config(10.0, None, Some(8000.0), None), &env);
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(continuity_config(10.0, None, Some(6000.0), None), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve applies");
        assert_eq!(
            replacement.inverter_capacity_va.to_bits(),
            6000.0_f64.to_bits(),
            "the replacement's configured inverter rating wins over the donor's"
        );
    }

    #[test]
    fn smaller_inverter_preserve_starts_with_idle_transient_output() {
        let env = base_env();
        let mut donor = battery(continuity_config(10.0, None, Some(8000.0), Some(0.9)), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        let donor_apparent_va = donor
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("donor active power")
            .hypot(
                donor
                    .telemetry()
                    .get(tk::REACTIVE_POWER_KVAR)
                    .expect("donor reactive power"),
            );
        assert!(
            donor_apparent_va > 5000.0,
            "precondition: the donor's active output exceeds the replacement's 5000 VA rating"
        );

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(continuity_config(10.0, None, Some(5000.0), Some(0.9)), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve with a smaller inverter applies");

        assert_eq!(replacement.inverter_capacity_va, 5000.0);
        assert_eq!(replacement.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
        assert_eq!(
            replacement.telemetry().get(tk::REACTIVE_POWER_KVAR),
            Some(0.0)
        );
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(hares_types::OperatingMode::Standby),
            "the replacement starts from checkpoint-idle transient output"
        );

        step_battery(&mut replacement, &env, 1.0, 60);
        let replacement_apparent_va = replacement
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("replacement active power")
            .hypot(
                replacement
                    .telemetry()
                    .get(tk::REACTIVE_POWER_KVAR)
                    .expect("replacement reactive power"),
            );
        assert!(
            replacement_apparent_va <= 5_010.000_001,
            "the first replacement step respects its 5000 VA inverter plus the 10 W standby load, got {replacement_apparent_va} VA"
        );
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(hares_types::OperatingMode::Discharging),
            "the preserved discharge setpoint resumes under the replacement's own rating"
        );
    }

    #[test]
    fn smaller_discharge_rating_with_the_same_inverter_starts_idle() {
        let env = base_env();
        let mut donor = battery(continuity_config(10.0, None, Some(8000.0), None), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        assert!(donor.telemetry().get(tk::ACTIVE_POWER_KW) < Some(-4000.0));

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let replacement_config = with_power_ratings(
            continuity_config(10.0, None, Some(8000.0), None),
            5000.0,
            3000.0,
        );
        let mut replacement = battery(replacement_config, &env);
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve with a smaller discharge rating applies");

        assert_eq!(replacement.inverter_capacity_va, 8000.0);
        assert_eq!(
            replacement.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(0.0),
            "the donor's 5 kW discharge cannot describe a replacement limited to 3 kW"
        );
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(hares_types::OperatingMode::Standby)
        );
    }

    #[test]
    fn smaller_hybrid_ac_rating_with_the_same_apparent_rating_starts_idle() {
        let dc_pv = hybrid_dc_pv();
        let env = env_with_pv_surface(&dc_pv);
        let mut donor = battery(hybrid_continuity_config(&dc_pv, 5000.0), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        assert!(donor.telemetry().get(tk::ACTIVE_POWER_KW) < Some(-4000.0));

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(hybrid_continuity_config(&dc_pv, 3000.0), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity hybrid preserve with a smaller AC rating applies");

        assert_eq!(replacement.inverter_capacity_va, 8000.0);
        assert_eq!(replacement.max_charge_w, 5000.0);
        assert_eq!(replacement.max_discharge_w, 5000.0);
        assert_eq!(
            replacement.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(0.0),
            "the donor's 5 kW output cannot describe a hybrid inverter limited to 3 kW"
        );
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(hares_types::OperatingMode::Standby)
        );
    }

    #[test]
    fn changed_hybrid_array_starts_with_idle_output() {
        let dc_pv = hybrid_dc_pv();
        let env = env_with_pv_surface(&dc_pv);
        let mut donor = battery(hybrid_continuity_config(&dc_pv, 5000.0), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        let donor_output = donor.telemetry().get(tk::ACTIVE_POWER_KW);
        assert!(donor_output < Some(-4000.0));
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");

        let mut identical = battery(hybrid_continuity_config(&dc_pv, 5000.0), &env);
        identical
            .apply_continuity_state(&state)
            .expect("identical hybrid preserve applies");
        assert_eq!(
            identical.telemetry().get(tk::ACTIVE_POWER_KW),
            donor_output,
            "an identical hybrid keeps its published output"
        );

        let mut changed_array = dc_pv.clone();
        changed_array.capacity_w = 6000.0;
        let mut replacement = battery(hybrid_continuity_config(&changed_array, 5000.0), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("hybrid preserve with a different array applies");
        assert_eq!(
            replacement.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(0.0),
            "the donor array's output cannot describe the replacement array"
        );
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(hares_types::OperatingMode::Standby)
        );
    }

    #[test]
    fn active_rating_change_does_not_restore_donor_der_response_telemetry() {
        let env = base_env();
        let mut settings = der1547_settings(true);
        settings.volt_watt = Some(Default::default());
        let mut donor = battery(
            continuity_config(10.0, Some(settings.clone()), Some(8000.0), None),
            &env,
        );
        step_battery(&mut donor, &env, 0.9, 60);
        assert_ne!(donor.telemetry().get(tk::DER1547_VW_LIMIT_PU), Some(0.0));

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let replacement_config = with_power_ratings(
            continuity_config(10.0, Some(settings), Some(8000.0), None),
            3000.0,
            3000.0,
        );
        let mut replacement = battery(replacement_config, &env);
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve with a smaller active-power rating applies");

        assert_eq!(replacement.inverter_capacity_va, 8000.0);
        assert_eq!(
            replacement.telemetry().get(tk::DER1547_VV_Q_PU),
            Some(0.0),
            "the response stays idle with the replacement's transient output"
        );
        assert_eq!(
            replacement.telemetry().get(tk::DER1547_VW_LIMIT_PU),
            Some(0.0),
            "a response normalized by the donor's active-power rating cannot describe the replacement"
        );
    }

    #[test]
    fn inverter_change_does_not_restore_donor_der_response_telemetry() {
        let env = base_env();
        let mut donor = battery(
            continuity_config(10.0, Some(der1547_settings(true)), Some(5000.0), None),
            &env,
        );
        step_battery(&mut donor, &env, 0.9, 60);
        assert_ne!(
            donor.telemetry().get(tk::DER1547_VV_Q_PU),
            Some(0.0),
            "precondition: the donor publishes a live Volt-VAR response"
        );

        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut same_rating = battery(
            continuity_config(10.0, Some(der1547_settings(true)), Some(5000.0), None),
            &env,
        );
        same_rating
            .apply_continuity_state(&state)
            .expect("same-capacity same-rating preserve applies");
        assert_eq!(
            same_rating.telemetry().get(tk::DER1547_VV_Q_PU),
            donor.telemetry().get(tk::DER1547_VV_Q_PU),
            "an in-kind inverter keeps the donor's live DER telemetry"
        );

        let mut replacement = battery(
            continuity_config(10.0, Some(der1547_settings(true)), Some(8000.0), None),
            &env,
        );
        replacement
            .apply_continuity_state(&state)
            .expect("same-capacity preserve with a new inverter rating applies");

        assert_eq!(replacement.inverter_capacity_va, 8000.0);
        assert_eq!(
            replacement.telemetry().get(tk::DER1547_VV_Q_PU),
            Some(0.0),
            "a response normalized by the donor's 5000 VA rating cannot describe the 8000 VA replacement"
        );
    }

    #[test]
    fn changed_capacity_preserve_adopts_the_replacements_inverter_rating() {
        let env = base_env();
        let donor = battery(continuity_config(10.0, None, Some(8000.0), None), &env);
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(continuity_config(15.0, None, Some(6000.0), None), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("changed-capacity preserve applies");
        assert_eq!(
            replacement.inverter_capacity_va.to_bits(),
            6000.0_f64.to_bits(),
            "the replacement's configured inverter rating wins over the donor's"
        );
    }

    #[test]
    fn preserve_keeps_replacement_configured_import_and_export_limits() {
        let env = base_env();
        let make_cfg = |capacity_kwh: f64, initial_soc: f64, import_w: f64, export_w: f64| {
            let mut typed = continuity_config(capacity_kwh, None, None, None)
                .typed::<crate::BatteryConfig>()
                .expect("BatteryConfig");
            typed.initial_soc = Some(initial_soc);
            typed.standby_power_w = Some(0.0);
            typed.import_limit_w = Some(import_w);
            typed.export_limit_w = Some(export_w);
            EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), typed)
                .expect("typed battery config")
        };

        let mut donor = battery(make_cfg(10.0, 0.6, 1000.0, 2000.0), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("donor discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        let donor_w = donor
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .unwrap_or(0.0)
            .abs();
        assert!(
            (donor_w - 2000.0).abs() < 50.0,
            "precondition: donor clamped to its 2 kW export limit, got {donor_w} W"
        );
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");

        for (label, capacity_kwh) in [("same-capacity", 10.0), ("changed-capacity", 15.0)] {
            let mut replacement = battery(make_cfg(capacity_kwh, 0.3, 400.0, 500.0), &env);
            replacement
                .apply_continuity_state(&state)
                .expect("preserve applies");
            assert_eq!(
                replacement.telemetry().get(tk::ACTIVE_POWER_KW),
                Some(0.0),
                "{label}: a connection-limit change must keep restore-instant output idle"
            );
            replacement
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: -3000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .expect("replacement discharge setpoint");
            step_battery(&mut replacement, &env, 1.0, 60);
            let replacement_w = replacement
                .telemetry()
                .get(tk::ACTIVE_POWER_KW)
                .unwrap_or(0.0)
                .abs();
            assert!(
                (450.0..=520.0).contains(&replacement_w),
                "{label}: replacement configured a 500 W export limit but discharged at \
                 {replacement_w} W"
            );

            replacement
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 3000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .expect("replacement charge setpoint");
            step_battery(&mut replacement, &env, 1.0, 60);
            let charge_w = replacement
                .telemetry()
                .get(tk::ACTIVE_POWER_KW)
                .unwrap_or(0.0);
            assert!(
                (350.0..=420.0).contains(&charge_w),
                "{label}: replacement configured a 400 W import limit but charged at {charge_w} W"
            );
        }
    }

    #[test]
    fn preserve_keeps_replacement_configured_der_profile() {
        let env = base_env();
        let cat1 = crate::der1547::Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatI),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: None,
            priority: None,
        };
        let donor = battery(
            continuity_config(10.0, Some(der1547_settings(false)), None, None),
            &env,
        );
        let mut replacement = battery(continuity_config(10.0, Some(cat1), None, None), &env);
        assert_eq!(
            replacement
                .resolved_der()
                .expect("replacement DER")
                .grid_code,
            crate::GridCode::Ieee1547CatI,
            "precondition: replacement configures Cat I"
        );
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        replacement
            .apply_continuity_state(&state)
            .expect("a different configured DER profile must reconcile");
        assert_eq!(
            replacement
                .resolved_der()
                .expect("replacement DER")
                .grid_code,
            crate::GridCode::Ieee1547CatI,
            "replacement's configured Cat I DER profile must not be overwritten by donor Cat II"
        );
    }

    #[test]
    fn same_capacity_preserve_rejects_soc_outside_replacement_bounds() {
        let env = base_env();
        let make_window_cfg = |initial_soc: f64, min_soc: f64, max_soc: f64| {
            let mut typed = continuity_config(10.0, None, None, None)
                .typed::<crate::BatteryConfig>()
                .expect("BatteryConfig");
            typed.initial_soc = Some(initial_soc);
            typed.min_soc = Some(min_soc);
            typed.max_soc = Some(max_soc);
            typed.standby_power_w = Some(0.0);
            EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), typed)
                .expect("typed battery config")
        };

        let donor = battery(make_window_cfg(0.9, 0.0, 1.0), &env);
        let mut replacement = battery(make_window_cfg(0.2, 0.1, 0.5), &env);
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let result = replacement.apply_continuity_state(&state);
        assert!(
            result.is_err(),
            "donor SOC 0.9 is outside the replacement's [0.1, 0.5] window; Preserve accepted it \
             with SOC {:?}",
            replacement.telemetry().get(tk::SOC)
        );
    }

    #[test]
    fn same_capacity_preserve_rejects_non_finite_donor_soc() {
        let env = base_env();
        let donor = battery(capacity_config(10.0, 0.6), &env);
        let mut replacement = battery(capacity_config(10.0, 0.3), &env);
        let before = replacement.save_state().expect("checkpoint before");
        let EquipmentContinuityState::Battery(mut state) = donor
            .capture_continuity_state()
            .expect("donor captures continuity")
        else {
            panic!("battery captures a battery state");
        };
        state.checkpoint.soc = f64::NAN;
        let err = replacement
            .apply_continuity_state(&EquipmentContinuityState::Battery(state))
            .expect_err("a non-finite donor SOC must fail closed");
        assert!(err.to_string().contains("non-finite"), "{err}");
        assert_eq!(replacement.save_state().expect("checkpoint after"), before);
    }

    fn cat1_settings() -> crate::der1547::Der1547Settings {
        crate::der1547::Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatI),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: None,
            priority: None,
        }
    }

    #[test]
    fn latched_der_1547_trip_survives_a_battery_profile_change() {
        let env = base_env();
        let donor = tripped_donor(&env);
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(
            continuity_config(10.0, Some(cat1_settings()), None, None),
            &env,
        );
        replacement
            .apply_continuity_state(&state)
            .expect("a tripped pack can adopt a different configured profile");
        assert_eq!(
            replacement
                .resolved_der()
                .expect("replacement DER")
                .grid_code,
            crate::GridCode::Ieee1547CatI,
            "the replacement's configured profile wins"
        );
        assert_eq!(
            replacement.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the latched trip survives the profile change"
        );
    }

    #[test]
    fn volt_var_authority_change_across_profiles_refreshes_battery_q_source() {
        let env = base_env();
        let mut donor = battery(
            continuity_config(10.0, Some(der1547_settings(true)), None, None),
            &env,
        );
        step_battery(&mut donor, &env, 0.9, 60);
        assert_eq!(donor.telemetry().get(tk::Q_SOURCE), Some(4.0));
        let state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let mut replacement = battery(
            continuity_config(10.0, Some(cat1_settings()), None, None),
            &env,
        );
        replacement
            .apply_continuity_state(&state)
            .expect("the profile change with a Volt-VAR authority drop applies");
        assert_eq!(
            replacement
                .resolved_der()
                .expect("replacement DER")
                .grid_code,
            crate::GridCode::Ieee1547CatI
        );
        assert_eq!(
            replacement.telemetry().get(tk::Q_SOURCE),
            Some(0.0),
            "dropping Volt-VAR refreshes the published reactive source"
        );
    }

    #[test]
    fn preserve_adopts_replacement_configured_power_factor_and_keeps_live_override() {
        let env = base_env();

        // 1. Configured baseline authority (same-capacity and stepped online):
        // donor configures 0.9 PF with no live override; replacement configures
        // unity PF (1.0). The replacement's configured baseline must win,
        // refresh online q_source, and drop stale donor reactive flow.
        let mut donor = battery(continuity_config(10.0, None, None, Some(0.9)), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("donor discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        assert_eq!(donor.telemetry().get(tk::Q_SOURCE), Some(2.0));
        assert!(
            donor
                .telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .expect("donor Q")
                .abs()
                > 0.5,
            "precondition: donor publishes non-zero Q at 0.9 PF"
        );
        let baseline_state = donor
            .capture_continuity_state()
            .expect("battery captures continuity");

        let mut replacement = battery(continuity_config(10.0, None, None, Some(1.0)), &env);
        replacement
            .apply_continuity_state(&baseline_state)
            .expect("preserve applies across configured PF change");
        assert_eq!(
            replacement.telemetry().get(tk::Q_SOURCE),
            Some(0.0),
            "reconciling configured PF to unity refreshes online q_source"
        );
        assert_eq!(
            replacement.telemetry().get(tk::REACTIVE_POWER_KVAR),
            Some(0.0),
            "donor reactive flow must not be restored across a configured PF authority change"
        );
        replacement
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("replacement discharge setpoint");
        step_battery(&mut replacement, &env, 1.0, 60);
        let q_kvar = replacement
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("replacement Q");
        assert!(
            q_kvar.abs() < 1e-6,
            "replacement configured unity PF must win over donor baseline 0.9 PF; got {q_kvar} kvar"
        );

        // 2. Changed-capacity branch must also keep replacement configured PF.
        let mut larger = battery(continuity_config(15.0, None, None, Some(1.0)), &env);
        larger
            .apply_continuity_state(&baseline_state)
            .expect("changed-capacity preserve applies");
        assert_eq!(larger.telemetry().get(tk::Q_SOURCE), Some(0.0));
        larger
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("larger discharge setpoint");
        step_battery(&mut larger, &env, 1.0, 60);
        let larger_q = larger
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("larger Q");
        assert!(
            larger_q.abs() < 1e-6,
            "changed-capacity replacement must keep its configured unity PF; got {larger_q} kvar"
        );

        // 3. Genuine live PowerFactorSetpoint override must be preserved, and
        // releasing reactive control must restore the replacement's configured baseline.
        let mut live_donor = battery(continuity_config(10.0, None, None, Some(0.95)), &env);
        live_donor
            .apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.85 })
            .expect("live PF override");
        live_donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("live donor discharge");
        step_battery(&mut live_donor, &env, 1.0, 60);
        let live_donor_q = live_donor.telemetry().get(tk::REACTIVE_POWER_KVAR);
        let live_state = live_donor
            .capture_continuity_state()
            .expect("live donor captures continuity");

        let mut live_replacement = battery(continuity_config(10.0, None, None, Some(1.0)), &env);
        live_replacement
            .apply_continuity_state(&live_state)
            .expect("preserve keeps live PowerFactorSetpoint override");
        assert_eq!(live_replacement.telemetry().get(tk::Q_SOURCE), Some(2.0));
        assert_eq!(
            live_replacement.telemetry().get(tk::REACTIVE_POWER_KVAR),
            live_donor_q,
            "an unchanged live PF override keeps the donor's immediate reactive output even when configured baselines differ"
        );
        step_battery(&mut live_replacement, &env, 1.0, 60);
        let live_q = live_replacement
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("live override Q");
        assert!(
            live_q.abs() > 0.5,
            "transferred live PowerFactorSetpoint(0.85) must stay active; got {live_q} kvar"
        );
        live_replacement
            .apply_control(&ControlSignal::ReactiveModeRelease)
            .expect("release reactive mode");
        step_battery(&mut live_replacement, &env, 1.0, 60);
        let released_q = live_replacement
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("released Q");
        assert!(
            released_q.abs() < 1e-6,
            "releasing reactive mode must restore replacement configured unity PF; got {released_q} kvar"
        );

        // The changed-capacity branch owns its own reconciliation call site and
        // must preserve a live PowerFactorSetpoint override the same way.
        let mut changed_live = battery(continuity_config(15.0, None, None, Some(1.0)), &env);
        changed_live
            .apply_continuity_state(&live_state)
            .expect("changed-capacity preserve keeps live PowerFactorSetpoint override");
        assert_eq!(
            changed_live.telemetry().get(tk::Q_SOURCE),
            Some(2.0),
            "a live PF override keeps its reactive source across changed capacity"
        );
        changed_live
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("changed-capacity live-override discharge");
        step_battery(&mut changed_live, &env, 1.0, 60);
        let changed_live_q = changed_live
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("changed-capacity live override Q");
        assert!(
            changed_live_q.abs() > 0.5,
            "transferred live PowerFactorSetpoint(0.85) must stay active across changed capacity; got {changed_live_q} kvar"
        );
        changed_live
            .apply_control(&ControlSignal::ReactiveModeRelease)
            .expect("changed-capacity release reactive mode");
        step_battery(&mut changed_live, &env, 1.0, 60);
        let changed_released_q = changed_live
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("changed-capacity released Q");
        assert!(
            changed_released_q.abs() < 1e-6,
            "releasing reactive mode after changed capacity must restore configured unity PF; got {changed_released_q} kvar"
        );

        // Defaulted and explicit unity configuration have identical effective
        // authority, so they must not discard matching immediate output.
        let mut defaulted_donor = battery(continuity_config(10.0, None, None, None), &env);
        defaulted_donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("defaulted-PF donor discharge");
        step_battery(&mut defaulted_donor, &env, 1.0, 60);
        let defaulted_state = defaulted_donor
            .capture_continuity_state()
            .expect("defaulted-PF donor captures continuity");
        let mut explicit_unity = battery(continuity_config(10.0, None, None, Some(1.0)), &env);
        explicit_unity
            .apply_continuity_state(&defaulted_state)
            .expect("defaulted and explicit unity PF are compatible");
        assert_eq!(explicit_unity.telemetry().get(tk::Q_SOURCE), Some(0.0));
        assert_eq!(
            explicit_unity.core_output(),
            defaulted_donor.core_output(),
            "defaulted and explicit unity PF must preserve matching immediate output"
        );
    }

    #[test]
    fn preserve_adopts_non_unity_replacement_power_factor_with_unchanged_q_source() {
        let env = base_env();
        let configured = |power_factor| {
            let mut typed = continuity_config(10.0, None, None, Some(power_factor))
                .typed::<BatteryConfig>()
                .expect("BatteryConfig");
            typed.standby_power_w = Some(0.0);
            EquipmentConfig::from_typed("B".to_string(), "Battery".to_string(), typed)
                .expect("typed battery config")
        };
        let mut donor = battery(configured(0.9), &env);
        donor
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("donor discharge setpoint");
        step_battery(&mut donor, &env, 1.0, 60);
        assert_eq!(donor.telemetry().get(tk::Q_SOURCE), Some(2.0));
        let state = donor
            .capture_continuity_state()
            .expect("battery captures continuity");

        let mut replacement = battery(configured(0.95), &env);
        replacement
            .apply_continuity_state(&state)
            .expect("preserve applies between non-unity configured power factors");
        assert_eq!(
            replacement.telemetry().get(tk::Q_SOURCE),
            Some(2.0),
            "both non-unity baselines publish the power-factor source"
        );
        assert_eq!(
            replacement.telemetry().get(tk::REACTIVE_POWER_KVAR),
            Some(0.0),
            "the donor's 0.9-PF flow must not survive onto the 0.95-PF replacement"
        );

        step_battery(&mut replacement, &env, 1.0, 60);
        let active_power = replacement
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("replacement active power");
        let reactive_power = replacement
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("replacement reactive power");
        let expected_reactive = active_power * 0.95_f64.acos().tan();
        assert!(
            (reactive_power - expected_reactive).abs() < 1e-9,
            "replacement must publish Q=P*tan(acos(0.95))={expected_reactive}, got {reactive_power} at P={active_power}"
        );
    }
}
