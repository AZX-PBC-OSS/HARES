use hares_types::{DRLevel, EvConnectionState, OperatingMode};
use serde::{Deserialize, Serialize};

/// Extra EV live step-published fields carried inside [`crate::serial::CoreRollbackEnvelope`]
/// when rolling back a failed checkpoint restore.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct EvRollbackExtra {
    pub(super) active_power_w: f64,
    pub(super) reactive_power_var: f64,
    pub(super) heater_draw_w: f64,
    pub(super) heater_active: bool,
    pub(super) v2l_active: bool,
    pub(super) v2l_power_w: f64,
    pub(super) last_mode: OperatingMode,
    pub(super) ohmic_loss_w: f64,
    pub(super) pack_net_charge_w: f64,
    pub(super) der1547_vv_q_pu: f64,
    pub(super) der1547_vw_limit_pu: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct EvCheckpoint {
    pub(super) soc: f64,
    pub(super) connection_state: EvConnectionState,
    pub(super) away_charger_power_w: f64,
    pub(super) active_power_w: f64,
    pub(super) power_limit_w: Option<f64>,
    pub(super) power_setpoint_w: Option<f64>,
    pub(super) power_setpoint_min_soc: Option<f64>,
    pub(super) power_setpoint_max_soc: Option<f64>,
    pub(super) dr_level: DRLevel,
    pub(super) dr_duration_remaining_s: Option<f64>,
    pub(super) soc_target: Option<f64>,
    pub(super) soc_target_min: Option<f64>,
    pub(super) soc_target_max: Option<f64>,
    pub(super) battery_temp_c: f64,
    pub(super) ready_soc: f64,
    pub(super) ready_by_hour: Option<f64>,
    pub(super) ready_by_soc: Option<f64>,
    pub(super) v2l_enabled: bool,
    pub(super) v2l_soc_reserve: f64,
    pub(super) v2l_max_discharge_w: f64,
    pub(super) v2g_enabled: bool,
    pub(super) v2g_soc_reserve: f64,
    pub(super) v2g_max_discharge_w: f64,
    pub(super) degradation: crate::battery::degradation::DegradationState,
    pub(super) rainflow: crate::battery::degradation::RainflowCounter,
    pub(super) last_daily_update_day: i32,
    /// Reactive-power override [VAR]. `None` = no override (baseline
    /// power-factor path); `Some(0.0)` is a commanded zero.
    pub(super) q_setpoint_var: Option<f64>,
    /// Source of the external reactive setpoint: 0 = none,
    /// 1 = ReactiveSetpoint, 3 = PowerSetpoint.reactive_power_var.
    pub(super) q_setpoint_source: u8,
    pub(super) power_factor: f64,
    /// Which reactive authority drives the inverter this step.
    pub(super) reactive_mode: crate::der1547_voltage::ReactiveControlMode,
    /// The live apparent-power rating [VA], which a live reconfiguration may
    /// have changed since the equipment was built.
    pub(super) charger_capacity_va: f64,
    /// The live inverter priority, when a runtime
    /// `ControlSignal::InverterPriorityMode` pinned one. `None` keeps the
    /// priority the live `der_1547` profile resolves.
    pub(super) inverter_priority_override: Option<hares_types::InverterPriority>,
    /// Cumulative drive energy [J] dispatched but not deliverable by the
    /// pack; see `Ev::drive_shortfall_j`.
    pub(super) drive_shortfall_j: f64,
    /// Drive energy [J] dispatched since the last step, awaiting its
    /// thermal application (I²R at the equivalent discharge current) — see
    /// `Ev::pending_drive_j`.
    pub(super) pending_drive_j: f64,
    /// Reactive power emitted on the last step [VAR] - same signed value
    /// on port, CoreOutput, and telemetry, keyed on the inverter leg (the
    /// charge/export conversion only; the DC-fed pack heater produces no
    /// vars). A home checkpoint preserves the step-published flow because
    /// its inverter-leg basis is not derivable at restore; an off-home
    /// checkpoint writes zero for its absent residential port.
    pub(super) reactive_power_var: f64,
    /// Actual post-cap heater draw on the last step [W] — pack-side DC,
    /// funding the port total's heater AC-equivalent share. Checkpointed
    /// for the same reason as the reactive flow: its charge-leg/heater
    /// basis is transient step state, not derivable at restore. A
    /// disconnected or unsupplied away checkpoint writes zero rather than
    /// restoring a heater load with no supply. `heater_active` is derived
    /// from the restored draw (draw > 0), not checkpointed.
    pub(super) heater_draw_w: f64,
    /// Whether the inverter was reactive-online on the last step, so a zero
    /// published source distinguishes a genuine offline state from an online
    /// unity-power-factor step.
    pub(super) reactive_online: bool,
    /// The reactive-power source published on the last step. Grid and
    /// connection availability are not checkpointed, so the source cannot
    /// be re-derived faithfully from the reactive mode alone.
    pub(super) q_source: f64,
    /// V2L dispatch state on the last step: true when a discharge dispatch
    /// was latched (negative setpoint with V2L/V2G enabled) — the step keys
    /// it on dispatch **presence**, not the computed export, so it stays
    /// true at the reserve floor and under export DR while the export
    /// itself computes to exactly zero. A home checkpoint preserves it
    /// because no checkpointed basis reproduces it: the mode is `Off` in
    /// those corners (zero pack net rate), so deriving it from `last_mode`
    /// diverges exactly where `island_source_available` reads it. Off-home
    /// checkpoints write false.
    pub(super) v2l_active: bool,
    /// V2L export magnitude on the last step [kW] — zero exactly when the
    /// dispatch computed no export (floor-held or DR-zeroed). Checkpointed
    /// A home checkpoint preserves it for the same reason as `v2l_active`:
    /// the port sign alone cannot distinguish a dispatched zero export from
    /// an idle connection. Off-home checkpoints write zero.
    pub(super) v2l_power_w: f64,
    /// Actual charge intake of the away session on the last step [kW] —
    /// the intake after taper, never the rating, never overloaded with
    /// heater draw; the charge-side counterpart of `v2l_power_w` and
    /// the documented way away charging is observed
    /// (`AWAY_CHARGE_POWER_KW`). Checkpointed verbatim because its basis
    /// (the away charge leg) is not derivable at restore: the away state
    /// publishes zero port power, so no checkpointed column reconstructs
    /// the intake, and leaving it zero misreports an active away session
    /// until the next step.
    pub(super) away_charge_actual_w: f64,
    /// Operating mode computed on the last step; `update_control` reports
    /// it between steps (mode is a step outcome, keyed on the pack-side
    /// net charge rate and the export leg; see `classify_mode`). A home
    /// checkpoint preserves it; an off-home checkpoint writes `Off`.
    pub(super) last_mode: OperatingMode,
    /// The live grid-code controller (profile, run state and
    /// voltage-response filters), absent when the layer was removed by a
    /// live reconfiguration, plus the unconfigured layer's excursion count
    /// and warn latch.
    pub(super) der1547: Option<crate::der1547::Der1547ControllerSnapshot>,
    pub(super) der1547_unconfigured_excursions: u32,
    pub(super) der1547_unconfigured_warned: bool,
    pub(super) der1547_unconfigured_in_excursion: bool,
}
