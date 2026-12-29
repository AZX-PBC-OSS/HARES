//! Versioned equipment-local checkpoint blob for the composite model.

use chrono::{DateTime, FixedOffset};
use hares_types::{
    DRLevel, HaresError, HvacControllerMetadata, OperatingMode, ScheduleSourceState, ThermostatAxis,
};
use serde::{Deserialize, Serialize};

use crate::hvac::heat_pump::defrost::DefrostCycleTracker;
use crate::hvac::thermostat::{RuntimeSetpointOverride, ThermostatMode};

use super::controls::OutdoorMode;

/// Persisted outdoor-unit state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutdoorCheckpointState {
    pub active_mode: OutdoorMode,
    pub last_non_off_mode: Option<OutdoorMode>,
    pub elapsed_since_reversal_s: f64,
    pub pan_heater_on: bool,
    pub defrost_tracker: DefrostCycleTracker,
    pub ctrl_duty_cycle: f64,
    pub ctrl_load_fraction: f64,
    pub ctrl_power_limit_w: Option<f64>,
    pub ctrl_mode_override: Option<OperatingMode>,
    pub dr_level: DRLevel,
    pub dr_load_fraction: f64,
    pub dr_duty_cycle: f64,
    pub dr_duration_remaining_s: Option<f64>,
    pub max_capacity_fraction: f64,
    /// Persisted HVAC controller capability metadata.
    pub controller: HvacControllerMetadata,
}

/// Persisted per-head state in canonical `(ZoneId, head_id)` order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeadCheckpointState {
    pub mode: ThermostatMode,
    pub runtime_setpoints: Option<RuntimeSetpointOverride>,
    pub last_mode_switch_at: Option<DateTime<FixedOffset>>,
    pub mode_start_at: Option<DateTime<FixedOffset>>,
    pub thermostat_hysteresis_c: f64,
    /// Configured switching band `[C]` the head's thermostat restores when no
    /// explicit event band is active.
    pub configured_hysteresis_c: f64,
    pub mode_override: Option<OperatingMode>,
    pub last_shr: Option<f64>,
    pub last_adp_c: f64,
    pub last_bypass_factor: f64,
    pub last_delivery_q_w: f64,
    pub last_thermal_output_w: f64,
    pub last_sensible_cooling_w: f64,
    pub last_coil_sensible_cooling_w: f64,
    pub last_latent_cooling_w: f64,
    pub last_electric_w: f64,
    pub last_reactive_var: f64,
    pub last_unmet_heating_w: f64,
    pub last_unmet_cooling_w: f64,
    pub last_fan_w: f64,
    pub last_called_axis: Option<ThermostatAxis>,
    pub heating_source_state: ScheduleSourceState,
    pub cooling_source_state: ScheduleSourceState,
}

/// Complete persisted state for one [`MultiHeadMiniSplit`](super::MultiHeadMiniSplit).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MultiHeadCheckpointState {
    /// Canonical `(zone_id, head_id)` topology fingerprint.
    pub topology: Vec<(u16, String)>,
    pub outdoor: OutdoorCheckpointState,
    pub heads: Vec<HeadCheckpointState>,
    pub last_operating_mode: OperatingMode,
    pub last_electric_w: f64,
    pub last_reactive_var: f64,
    pub last_thermal_output_w: Option<f64>,
    pub last_sensible_cooling_w: Option<f64>,
    pub last_latent_cooling_w: Option<f64>,
    pub last_cop: Option<f64>,
    pub last_main_power_w: Option<f64>,
    pub last_electric_heating_w: f64,
    pub last_electric_cooling_w: f64,
    pub last_nominal_draw_w: Option<f64>,
    pub last_speed_index: u8,
    pub last_plr: f64,
    pub last_plf: f64,
    pub last_rtf: f64,
    pub last_defrost_active: bool,
    pub last_crankcase_w: f64,
    pub last_pan_heater_w: f64,
}

fn check_finite_non_negative(owner: &str, name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() || value < 0.0 {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split '{owner}' checkpoint: {name} must be finite and non-negative, got {value}"
        )));
    }
    Ok(())
}

fn check_finite(owner: &str, name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split '{owner}' checkpoint: {name} must be finite, got {value}"
        )));
    }
    Ok(())
}

fn check_finite_non_positive(owner: &str, name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() || value > 0.0 {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split '{owner}' checkpoint: {name} has an invalid delivery sign; expected a finite non-positive value, got {value}"
        )));
    }
    Ok(())
}

fn check_unit(owner: &str, name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split '{owner}' checkpoint: {name} must be finite in [0, 1], got {value}"
        )));
    }
    Ok(())
}

impl MultiHeadCheckpointState {
    /// Validate the whole blob before any state mutation.
    pub fn validate(
        &self,
        equipment_name: &str,
        expected_topology: &[(u16, String)],
    ) -> crate::Result<()> {
        let owner = equipment_name;
        if self.topology != expected_topology {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint topology mismatch: expected {expected_topology:?}, got {:?}",
                self.topology
            )));
        }
        if self.heads.len() != expected_topology.len() {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint head count {} does not match topology count {}",
                self.heads.len(),
                expected_topology.len()
            )));
        }
        let outdoor = &self.outdoor;
        if outdoor.last_non_off_mode == Some(OutdoorMode::Off) {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: outdoor.last_non_off_mode must not be Off"
            )));
        }
        if outdoor.active_mode != OutdoorMode::Off
            && outdoor.last_non_off_mode != Some(outdoor.active_mode)
        {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: outdoor.active_mode {:?} contradicts last_non_off_mode {:?}",
                outdoor.active_mode, outdoor.last_non_off_mode
            )));
        }
        let operating_mode_consistent = matches!(
            (self.last_operating_mode, outdoor.active_mode),
            (OperatingMode::Heating, OutdoorMode::Heating)
                | (OperatingMode::Cooling, OutdoorMode::Cooling)
                | (
                    OperatingMode::Off | OperatingMode::Standby,
                    OutdoorMode::Off
                )
        );
        if !operating_mode_consistent {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: last_operating_mode {:?} contradicts outdoor.active_mode {:?}",
                self.last_operating_mode, outdoor.active_mode
            )));
        }
        check_finite_non_negative(
            owner,
            "outdoor.elapsed_since_reversal_s",
            outdoor.elapsed_since_reversal_s,
        )?;
        check_unit(owner, "outdoor.ctrl_duty_cycle", outdoor.ctrl_duty_cycle)?;
        check_unit(
            owner,
            "outdoor.ctrl_load_fraction",
            outdoor.ctrl_load_fraction,
        )?;
        if let Some(limit) = outdoor.ctrl_power_limit_w {
            check_finite_non_negative(owner, "outdoor.ctrl_power_limit_w", limit)?;
        }
        check_unit(owner, "outdoor.dr_load_fraction", outdoor.dr_load_fraction)?;
        check_unit(owner, "outdoor.dr_duty_cycle", outdoor.dr_duty_cycle)?;
        if let Some(remaining) = outdoor.dr_duration_remaining_s {
            check_finite_non_negative(owner, "outdoor.dr_duration_remaining_s", remaining)?;
        }
        check_unit(
            owner,
            "outdoor.max_capacity_fraction",
            outdoor.max_capacity_fraction,
        )?;
        let tracker = &outdoor.defrost_tracker;
        check_finite_non_negative(
            owner,
            "defrost.accumulated_frost_s",
            tracker.accumulated_frost_s,
        )?;
        check_finite_non_negative(
            owner,
            "defrost.defrost_elapsed_s",
            tracker.defrost_elapsed_s,
        )?;
        if !tracker.cycle_duration_s.is_finite() || tracker.cycle_duration_s <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: defrost.cycle_duration_s must be finite and positive, got {}",
                tracker.cycle_duration_s
            )));
        }
        if !tracker.max_defrost_duration_s.is_finite() || tracker.max_defrost_duration_s <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: defrost.max_defrost_duration_s must be finite and positive, got {}",
                tracker.max_defrost_duration_s
            )));
        }
        check_unit(
            owner,
            "defrost.ewma_time_fraction",
            tracker.ewma_time_fraction,
        )?;

        for (index, head) in self.heads.iter().enumerate() {
            let label = format!("heads[{index}] ('{}')", expected_topology[index].1);
            check_finite(owner, &format!("{label}.last_adp_c"), head.last_adp_c)?;
            check_unit(
                owner,
                &format!("{label}.last_bypass_factor"),
                head.last_bypass_factor,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_delivery_q_w"),
                head.last_delivery_q_w,
            )?;
            check_finite(
                owner,
                &format!("{label}.last_thermal_output_w"),
                head.last_thermal_output_w,
            )?;
            check_finite_non_positive(
                owner,
                &format!("{label}.last_sensible_cooling_w"),
                head.last_sensible_cooling_w,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_coil_sensible_cooling_w"),
                head.last_coil_sensible_cooling_w,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_latent_cooling_w"),
                head.last_latent_cooling_w,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_electric_w"),
                head.last_electric_w,
            )?;
            check_finite(
                owner,
                &format!("{label}.last_reactive_var"),
                head.last_reactive_var,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_unmet_heating_w"),
                head.last_unmet_heating_w,
            )?;
            check_finite_non_negative(
                owner,
                &format!("{label}.last_unmet_cooling_w"),
                head.last_unmet_cooling_w,
            )?;
            check_finite_non_negative(owner, &format!("{label}.last_fan_w"), head.last_fan_w)?;
            if let Some(shr) = head.last_shr {
                check_unit(owner, &format!("{label}.last_shr"), shr)?;
            }
            if let Some(runtime) = head.runtime_setpoints {
                for (name, value) in [
                    ("heating_c", runtime.heating_c),
                    ("cooling_c", runtime.cooling_c),
                    ("deadband_c", runtime.deadband_c),
                ] {
                    if let Some(v) = value {
                        check_finite(owner, &format!("{label}.runtime_setpoints.{name}"), v)?;
                    }
                }
            }
            check_finite(
                owner,
                &format!("{label}.thermostat_hysteresis_c"),
                head.thermostat_hysteresis_c,
            )?;
            check_finite(
                owner,
                &format!("{label}.configured_hysteresis_c"),
                head.configured_hysteresis_c,
            )?;
        }

        let head_electric_w: f64 = self.heads.iter().map(|head| head.last_electric_w).sum();
        if head_electric_w != self.last_electric_w {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: per-head electric contributions {head_electric_w} W do not sum to the meter {} W",
                self.last_electric_w
            )));
        }
        let head_reactive_var: f64 = self.heads.iter().map(|head| head.last_reactive_var).sum();
        if head_reactive_var != self.last_reactive_var {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: per-head reactive contributions {head_reactive_var} var do not sum to the meter {} var",
                self.last_reactive_var
            )));
        }
        check_finite_non_negative(owner, "last_electric_w", self.last_electric_w)?;
        check_finite(owner, "last_reactive_var", self.last_reactive_var)?;
        if let Some(value) = self.last_thermal_output_w {
            check_finite(owner, "last_thermal_output_w", value)?;
        }
        if let Some(value) = self.last_sensible_cooling_w {
            check_finite_non_positive(owner, "last_sensible_cooling_w", value)?;
        }
        if let Some(value) = self.last_latent_cooling_w {
            check_finite_non_positive(owner, "last_latent_cooling_w", value)?;
        }
        if let Some(value) = self.last_cop {
            check_finite_non_negative(owner, "last_cop", value)?;
        }
        if let Some(value) = self.last_main_power_w {
            check_finite_non_negative(owner, "last_main_power_w", value)?;
        }
        check_finite_non_negative(
            owner,
            "last_electric_heating_w",
            self.last_electric_heating_w,
        )?;
        check_finite_non_negative(
            owner,
            "last_electric_cooling_w",
            self.last_electric_cooling_w,
        )?;
        if let Some(value) = self.last_nominal_draw_w {
            check_finite_non_negative(owner, "last_nominal_draw_w", value)?;
        }
        check_finite_non_negative(owner, "last_plr", self.last_plr)?;
        check_unit(owner, "last_plf", self.last_plf)?;
        check_unit(owner, "last_rtf", self.last_rtf)?;
        check_finite_non_negative(owner, "last_crankcase_w", self.last_crankcase_w)?;
        check_finite_non_negative(owner, "last_pan_heater_w", self.last_pan_heater_w)?;
        let head_thermal_output_w: f64 = self
            .heads
            .iter()
            .map(|head| head.last_thermal_output_w)
            .sum();
        if self.last_thermal_output_w != Some(head_thermal_output_w) {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: per-head thermal contributions {head_thermal_output_w} W do not sum to the aggregate {:?} W",
                self.last_thermal_output_w
            )));
        }
        let head_sensible_cooling_w: f64 = self
            .heads
            .iter()
            .map(|head| head.last_sensible_cooling_w)
            .sum();
        if self.last_sensible_cooling_w != Some(head_sensible_cooling_w) {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: per-head sensible-cooling contributions {head_sensible_cooling_w} W do not sum to the aggregate {:?} W",
                self.last_sensible_cooling_w
            )));
        }
        let head_latent_cooling_w: f64 = self
            .heads
            .iter()
            .map(|head| head.last_latent_cooling_w)
            .sum();
        if self.last_latent_cooling_w != Some(-head_latent_cooling_w) {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: per-head latent-cooling contributions {head_latent_cooling_w} W do not sum to the aggregate {:?} W",
                self.last_latent_cooling_w
            )));
        }
        if self.last_electric_heating_w + self.last_electric_cooling_w != self.last_electric_w {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: end-use electric channels {} W + {} W do not sum to the meter {} W",
                self.last_electric_heating_w, self.last_electric_cooling_w, self.last_electric_w
            )));
        }
        let expected_heating_w = match self.last_operating_mode {
            OperatingMode::Heating => self.last_electric_w,
            OperatingMode::Cooling => 0.0,
            OperatingMode::Off | OperatingMode::Standby
                if outdoor.last_non_off_mode == Some(OutdoorMode::Cooling) =>
            {
                0.0
            }
            OperatingMode::Off | OperatingMode::Standby => self.last_electric_w,
            _ => unreachable!("operating-mode consistency was validated above"),
        };
        let expected_cooling_w = self.last_electric_w - expected_heating_w;
        if self.last_electric_heating_w != expected_heating_w
            || self.last_electric_cooling_w != expected_cooling_w
        {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: end-use electric channels {} W heating + {} W cooling contradict mode {:?} and last non-off mode {:?}",
                self.last_electric_heating_w,
                self.last_electric_cooling_w,
                self.last_operating_mode,
                outdoor.last_non_off_mode
            )));
        }
        let has_flow = self.last_electric_w != 0.0
            || self.last_reactive_var != 0.0
            || self.last_thermal_output_w.is_some_and(|value| value != 0.0)
            || self
                .last_sensible_cooling_w
                .is_some_and(|value| value != 0.0)
            || self.last_latent_cooling_w.is_some_and(|value| value != 0.0);
        if self.last_operating_mode.is_active() && !has_flow {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: active mode {:?} with zero flows",
                self.last_operating_mode
            )));
        }
        if self.last_operating_mode == OperatingMode::Off && has_flow {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{owner}' checkpoint: Off mode with nonzero flows (electric={} W, reactive={} var, thermal={:?} W)",
                self.last_electric_w, self.last_reactive_var, self.last_thermal_output_w
            )));
        }
        if let Some(thermal) = self.last_thermal_output_w {
            if thermal > 0.0 && !self.last_operating_mode.is_heating_variant() {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{owner}' checkpoint: positive thermal output {thermal} W contradicts mode {:?}",
                    self.last_operating_mode
                )));
            }
            if thermal < 0.0 && !self.last_operating_mode.is_cooling_variant() {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{owner}' checkpoint: negative thermal output {thermal} W contradicts mode {:?}",
                    self.last_operating_mode
                )));
            }
        }

        let mode = self.last_operating_mode;
        for (index, head) in self.heads.iter().enumerate() {
            let label = format!("heads[{index}] ('{}')", expected_topology[index].1);
            if head.last_thermal_output_w > 0.0 && !mode.is_heating_variant() {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{owner}' checkpoint: {label} positive thermal output {} W contradicts mode {mode:?}",
                    head.last_thermal_output_w
                )));
            }
            if head.last_thermal_output_w < 0.0 && !mode.is_cooling_variant() {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{owner}' checkpoint: {label} negative thermal output {} W contradicts mode {mode:?}",
                    head.last_thermal_output_w
                )));
            }
            if mode != OperatingMode::Cooling {
                for (name, value) in [
                    ("last_sensible_cooling_w", head.last_sensible_cooling_w),
                    (
                        "last_coil_sensible_cooling_w",
                        head.last_coil_sensible_cooling_w,
                    ),
                    ("last_latent_cooling_w", head.last_latent_cooling_w),
                ] {
                    if value != 0.0 {
                        return Err(HaresError::Equipment(format!(
                            "Multi Head Mini Split '{owner}' checkpoint: {label} cooling channel {name} {value} W must be zero outside Cooling mode {mode:?}"
                        )));
                    }
                }
            }
            let head_has_flow = head.last_electric_w != 0.0
                || head.last_reactive_var != 0.0
                || head.last_thermal_output_w != 0.0
                || head.last_sensible_cooling_w != 0.0
                || head.last_coil_sensible_cooling_w != 0.0
                || head.last_latent_cooling_w != 0.0;
            if mode == OperatingMode::Off && head_has_flow {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{owner}' checkpoint: {label} Off mode with nonzero flows (electric={} W, reactive={} var, thermal={} W, sensible={} W, latent={} W)",
                    head.last_electric_w,
                    head.last_reactive_var,
                    head.last_thermal_output_w,
                    head.last_sensible_cooling_w,
                    head.last_latent_cooling_w
                )));
            }
        }
        Ok(())
    }
}
