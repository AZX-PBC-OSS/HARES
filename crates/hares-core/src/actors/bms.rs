//! Battery Management System actor -- dispatches charge/discharge control
//! signals based on the configured `BmsMode`, PV production, grid prices,
//! and battery SOC.

use std::collections::HashMap;
use std::sync::Arc;

// The BMS's last-action allocation accumulator, read by the site's
// witness test only: the self-consumption re-evaluation reassigned
// `last_action` (a fresh `String`) on every charging and every
// discharging step, not only at the action's transition. The counting
// allocator is installed by this crate's test build alone.
#[cfg(test)]
thread_local! {
    static BMS_LAST_ACTION_SITE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The accumulator's read-and-reset, for the witness test. Thread-local:
/// the coverage build runs the suite in one process on many threads, so a
/// process-global accumulator would count other threads' BMS steps inside
/// this thread's witness window.
#[cfg(test)]
pub(crate) fn bms_last_action_site() -> u64 {
    BMS_LAST_ACTION_SITE.take()
}

use serde::{Deserialize, Serialize};

use chrono::{Datelike, Timelike};
use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_types::{
    BmsAction, BmsMode, BmsScheduleWindow, ControlCapabilities, ControlSignal, EnvironmentState,
    EquipmentId, GridExportRule, HaresError, StormWatchTrigger, Telemetry, TelemetryField,
    TelemetrySlotCache,
};

use crate::{Actor, ActorEquipment, ActorTarget};

/// BMS configuration parameters for the `BatteryManagementActor`
/// constructors, grouped so the constructors read as identity + config.
pub struct BmsParams {
    pub bms_mode: BmsMode,
    pub grid_export_rule: GridExportRule,
    pub max_charge_w: f64,
    pub max_discharge_w: f64,
    /// Day-ahead price schedule the BMS compares its price thresholds against.
    pub price_schedule: Option<Arc<[f64]>>,
    pub steps_per_day: usize,
    pub min_dwell_steps: usize,
}

/// SelfConsumption mode parameters shared by [`BatteryManagementActor`]'s
/// primary decision pass and its PV re-evaluator, mirroring the
/// `BmsMode::SelfConsumption` variant fields. All power fields are SI watts.
struct SelfConsumptionPolicy {
    min_soc: f64,
    max_soc: f64,
    solar_only_charging: bool,
    surplus_deadband_w: f64,
}

/// The battery direction a `SelfConsumption` hysteresis evaluation selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelfConsumptionDecision {
    Charge,
    Discharge,
    Idle,
}

/// Classifies a `SelfConsumption` step from its SI-watt surplus, SOC, and
/// held action. The deadband is compared in watts with no unit conversion.
/// Shared by the primary decision pass and the PV re-evaluator so the two
/// cannot drift; each caller keeps its own emission and lifecycle rules.
#[must_use]
fn classify_self_consumption(
    surplus_w: f64,
    soc: f64,
    policy: &SelfConsumptionPolicy,
    last_action: &str,
) -> SelfConsumptionDecision {
    let was_charging =
        last_action.contains("self_consumption:charge") && !last_action.contains(":discharge");
    let was_discharging = last_action.contains("self_consumption:discharge");

    let should_charge = if was_charging {
        surplus_w >= -policy.surplus_deadband_w && soc < policy.max_soc
    } else {
        surplus_w > policy.surplus_deadband_w && soc < policy.max_soc
    };
    let should_discharge = if was_discharging {
        surplus_w <= policy.surplus_deadband_w && soc > policy.min_soc
    } else {
        surplus_w < -policy.surplus_deadband_w && soc > policy.min_soc
    };

    if should_charge {
        SelfConsumptionDecision::Charge
    } else if should_discharge {
        SelfConsumptionDecision::Discharge
    } else {
        SelfConsumptionDecision::Idle
    }
}

pub struct BatteryManagementActor {
    name: String,
    battery: ActorTarget,
    equipment_id: Option<EquipmentId>,
    bms_mode: BmsMode,
    grid_export_rule: GridExportRule,
    charge_price_threshold: f64,
    discharge_price_threshold: f64,
    daily_avg_price: f64,
    current_day_ordinal0: u32,
    max_charge_w: f64,
    max_discharge_w: f64,
    price_schedule: Option<Arc<[f64]>>,
    steps_per_day: usize,
    last_action: String,
    storm_watch_active: bool,
    dr_active: bool,
    telemetry: Telemetry,
    step_count: usize,
    current_mode_entered_step: usize,
    min_dwell_steps: usize,
    dwell_blocked_count: f64,
    telemetry_cache: BmsTelemetryCache,
}

/// Per-channel slot caches for [`BatteryManagementActor`]'s hot-loop
/// telemetry writes, so a steady-state decision resolves each dense slot
/// without hashing its key. A generation mismatch (a checkpoint restore
/// that replaces the map, or a schema mutation) refreshes a cache in place.
#[derive(Debug, Default)]
struct BmsTelemetryCache {
    bms_action: TelemetrySlotCache,
    soc: TelemetrySlotCache,
    pv_kw: TelemetrySlotCache,
    load_kw: TelemetrySlotCache,
    bms_pv_stale_kw: TelemetrySlotCache,
    bms_pv_actual_kw: TelemetrySlotCache,
    bms_toggled: TelemetrySlotCache,
    bms_dwell_blocked: TelemetrySlotCache,
}

impl BatteryManagementActor {
    /// Takes over the decision state and telemetry of the actor this one
    /// is rebuilt to replace (with new prices): the dwell timer, action
    /// hysteresis, storm-watch and demand-response latches and counters
    /// carry over, and only the cached day and its price thresholds are
    /// dropped, so they are recomputed from this actor's prices on the
    /// next decision.
    pub(crate) fn take_over(&mut self, predecessor: &dyn Actor) -> Result<(), HaresError> {
        self.load_state(&predecessor.save_state()?)?;
        self.current_day_ordinal0 = u32::MAX;
        if let Some(telemetry) = predecessor.telemetry() {
            self.telemetry.clone_from(telemetry);
        }
        Ok(())
    }

    pub fn new(battery_name: &str, params: BmsParams) -> Self {
        Self::with_name(
            &format!("BatteryManagementActor:{battery_name}"),
            battery_name,
            params,
        )
    }

    /// The declared telemetry: the action code, the battery's SOC, the
    /// grid states the decision read, and the PV staleness pair.
    pub const OUTPUT_VARIABLES: &'static [TelemetryField] = &[
        TelemetryField::code_code(
            "bms_action",
            &["0", "1", "2", "3"],
            "The last action's code (see bms_action_code); -1 before the first decision",
        ),
        TelemetryField::ratio("soc", "The battery SOC the last decision read"),
        TelemetryField::power_kw("pv_kw", "The PV generation the last decision read"),
        TelemetryField::power_kw("load_kw", "The dwelling load the last decision read"),
        TelemetryField::power_kw(
            "bms_pv_stale_kw",
            "The stale (prior-step) PV estimate the decision used",
        ),
        TelemetryField::power_kw(
            "bms_pv_actual_kw",
            "The actual PV generation observed after the step",
        ),
        TelemetryField::state_flag(
            "bms_toggled",
            "1 when the last decision flipped the battery's direction",
        ),
        TelemetryField::state_flag(
            "bms_dwell_blocked",
            "1 when the min-dwell rule blocked a direction flip",
        ),
    ];

    pub fn with_name(name: &str, battery_name: &str, params: BmsParams) -> Self {
        let BmsParams {
            bms_mode,
            grid_export_rule,
            max_charge_w,
            max_discharge_w,
            price_schedule,
            steps_per_day,
            min_dwell_steps,
        } = params;
        // Why: soc = 0.0 as init sentinel means "no SOC reading yet" — the
        // BMS reads SOC from equipment_core on the first decide() call and
        // overwrites this. A true 0% SOC is physically possible only for a
        // deeply depleted battery; the unwrap_or(0.0) fallback in decide()
        // fires only when equipment_core lacks the battery entry, which
        // means the battery is unregistered — 0.0 as "unavailable" is safe
        // because the BMS enters idle:no_soc mode and never dispatches.
        let telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
        Self {
            name: name.to_string(),
            battery: ActorTarget {
                target: DispatchTarget::ByName(Arc::from(battery_name)),
                required: ControlCapabilities::POWER_SETPOINT
                    | ControlCapabilities::SOC_TARGET
                    | ControlCapabilities::POWER_LIMIT
                    | ControlCapabilities::GRID_CONNECT
                    | ControlCapabilities::SELF_CONSUMPTION,
            },
            equipment_id: None,
            bms_mode,
            grid_export_rule,
            charge_price_threshold: 0.0,
            discharge_price_threshold: f64::INFINITY,
            daily_avg_price: 0.0,
            current_day_ordinal0: u32::MAX,
            max_charge_w,
            max_discharge_w,
            price_schedule,
            steps_per_day,
            last_action: String::new(),
            storm_watch_active: false,
            dr_active: false,
            telemetry,
            step_count: 0,
            current_mode_entered_step: 0,
            min_dwell_steps,
            dwell_blocked_count: 0.0,
            telemetry_cache: BmsTelemetryCache::default(),
        }
    }

    pub fn last_action(&self) -> &str {
        &self.last_action
    }

    pub fn bms_mode(&self) -> &BmsMode {
        &self.bms_mode
    }

    fn read_soc(&self, env: &EnvironmentState) -> Option<f64> {
        let id = self.equipment_id?;
        env.equipment_core
            .get(&id)
            .and_then(|co| co.state.soc)
            .map(|s| s.get())
    }

    fn emit(&self, signal: ControlSignal, out: &mut Vec<DispatchRequest>) {
        // All BMS signals use `Schedule` tier: the BMS executes a pre-defined
        // battery management schedule (self-consumption, TOU optimisation,
        // backup reserve). It is not a user override or grid DR actor.
        out.push(DispatchRequest {
            target: self.battery.target.clone(),
            signal,
            priority: PriorityTier::Schedule,
        });
        // Every signal leaves through here; see `check_declared_signals`.
        debug_assert!(
            crate::actor::check_declared_signals(self, &out[out.len() - 1..]).is_ok(),
            "the battery manager sent {:?}, which its declared control capabilities omit",
            out[out.len() - 1].signal
        );
    }

    /// Clamp discharge power (negative `active_power_w`) based on grid export rule.
    ///
    /// `pv_w` is the caller's PV observation: the primary pass supplies its
    /// prior-step environment value, while re-evaluation supplies current-step PV.
    ///
    /// - `Unrestricted`: no clamping.
    /// - `Disabled`: clamp discharge so net export is zero (battery only offsets home load).
    /// - `SolarOnly`: clamp discharge so net export does not exceed PV generation.
    fn clamp_discharge_for_export(
        &self,
        discharge_w: f64,
        pv_w: f64,
        env: &EnvironmentState,
    ) -> f64 {
        // discharge_w is the raw magnitude (positive value) of desired discharge.
        match self.grid_export_rule {
            GridExportRule::Unrestricted => discharge_w,
            GridExportRule::Disabled => {
                // Battery can only offset home load, never export to grid.
                discharge_w.min(env.electrical.base_load_w.max(0.0))
            }
            GridExportRule::SolarOnly => {
                // Battery may discharge up to load + PV, so net grid export
                // (discharge - load) is at most PV generation.
                let max_allowed = (env.electrical.base_load_w.max(0.0) + pv_w).max(0.0);
                discharge_w.min(max_allowed)
            }
        }
    }

    /// Emits the shared `SelfConsumption` charge signal. `Disabled` grid export
    /// forces solar-only charging so the battery never charges from the grid.
    fn emit_self_consumption_charge(
        &self,
        policy: &SelfConsumptionPolicy,
        out: &mut Vec<DispatchRequest>,
    ) {
        let force_solar_only = matches!(self.grid_export_rule, GridExportRule::Disabled);
        self.emit(
            ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: policy.solar_only_charging || force_solar_only,
            },
            out,
        );
    }

    /// Emits the shared `SelfConsumption` discharge signal: a plain
    /// `SelfConsumption` signal when export is unrestricted, otherwise a
    /// `PowerSetpoint` clamped to the export rule. `pv_w` is passed explicitly
    /// so each caller supplies the same PV observation used for its decision.
    fn emit_self_consumption_discharge(
        &self,
        surplus_w: f64,
        pv_w: f64,
        env: &EnvironmentState,
        out: &mut Vec<DispatchRequest>,
    ) {
        match self.grid_export_rule {
            GridExportRule::Unrestricted => {
                self.emit(
                    ControlSignal::SelfConsumption {
                        enabled: true,
                        solar_only_charging: false,
                    },
                    out,
                );
            }
            GridExportRule::Disabled | GridExportRule::SolarOnly => {
                // During a hysteresis-held discharge, `surplus_w` can be non-negative
                // (up to `surplus_deadband_w`). Clamp the desired discharge magnitude
                // to `[0.0, max_discharge_w]` so a held discharge never flips sign
                // into a positive charge setpoint or emits `-0.0`.
                let raw_discharge = (-surplus_w).clamp(0.0, self.max_discharge_w.max(0.0));
                let clamped = self.clamp_discharge_for_export(raw_discharge, pv_w, env);
                let active_power_w = if clamped == 0.0 { 0.0 } else { -clamped };
                self.emit(
                    ControlSignal::PowerSetpoint {
                        active_power_w,
                        reactive_power_var: None,
                        min_soc: None,
                        max_soc: None,
                    },
                    out,
                );
            }
        }
    }

    /// Assigns the action string only when the content differs, so a
    /// held action's steady state allocates nothing (the string is a
    /// fresh `String` per assignment). Returns whether the action
    /// changed: the decide's toggle test is exactly "an assignment
    /// fired", because the guarded assignment fires only when the
    /// content differs.
    fn assign_action(&mut self, action: &'static str) -> bool {
        if self.last_action != action {
            #[cfg(test)]
            let site_before = hares_types::alloc_count::thread_allocations();
            self.last_action = action.into();
            #[cfg(test)]
            if let (Some(before), Some(after)) =
                (site_before, hares_types::alloc_count::thread_allocations())
            {
                BMS_LAST_ACTION_SITE
                    .with(|site| site.set(site.get().saturating_add(after.saturating_sub(before))));
            }
            true
        } else {
            false
        }
    }

    fn evaluate_mode(
        &mut self,
        mode: &BmsMode,
        env: &EnvironmentState,
        out: &mut Vec<DispatchRequest>,
    ) -> bool {
        match mode {
            BmsMode::Manual => self.assign_action("idle"),

            BmsMode::SelfConsumption {
                min_soc,
                max_soc,
                solar_only_charging,
                surplus_deadband_w,
            } => {
                let Some(soc) = self.read_soc(env) else {
                    return self.assign_action("idle:no_soc");
                };
                let pv = env.electrical.actual_pv_w_or_fallback();
                let load = env.electrical.base_load_w;
                let surplus = pv - load;
                let policy = SelfConsumptionPolicy {
                    min_soc: *min_soc,
                    max_soc: *max_soc,
                    solar_only_charging: *solar_only_charging,
                    surplus_deadband_w: *surplus_deadband_w,
                };

                if policy.solar_only_charging && env.electrical.actual_pv_w <= 0.0 {
                    self.emit(ControlSignal::GridConnect { connected: false }, out);
                    return self.assign_action("grid_disconnect:solar_only");
                }

                match classify_self_consumption(surplus, soc, &policy, &self.last_action) {
                    SelfConsumptionDecision::Charge => {
                        self.emit_self_consumption_charge(&policy, out);
                        self.assign_action("self_consumption:charge")
                    }
                    SelfConsumptionDecision::Discharge => {
                        self.emit_self_consumption_discharge(surplus, pv, env, out);
                        self.assign_action("self_consumption:discharge")
                    }
                    SelfConsumptionDecision::Idle => self.assign_action("idle:self_consumption"),
                }
            }

            BmsMode::TimeOfUseOptimization {
                reserve_soc,
                charge_threshold_percentile,
                discharge_threshold_percentile,
                solar_only_charging,
                price_deadband,
                min_duration_steps,
            } => {
                let day_ordinal0 = env.civil_time().ordinal0();
                if day_ordinal0 != self.current_day_ordinal0 {
                    self.recompute_tou_thresholds(
                        env,
                        *charge_threshold_percentile,
                        *discharge_threshold_percentile,
                    );
                }

                let Some(soc) = self.read_soc(env) else {
                    return self.assign_action("idle:no_soc");
                };
                let price = env.price_signal.electricity_price.unwrap_or(0.0);
                let deadband = *price_deadband;
                let effective_dwell = min_duration_steps.unwrap_or(self.min_dwell_steps);

                let was_charging = self.last_action.contains("tou:charge")
                    && !self.last_action.contains(":discharge");
                let was_discharging = self.last_action.contains("tou:discharge");

                // Dwell-time suppression for TOU action changes.
                let dwell_blocked = effective_dwell > 0
                    && self.steps_since_mode_change() < effective_dwell
                    && (was_charging || was_discharging);

                let should_charge = if was_charging {
                    price <= self.charge_price_threshold + deadband && soc < (1.0 - reserve_soc)
                } else if dwell_blocked && was_discharging {
                    // Dwell forces staying in discharge — suppress charge evaluation.
                    false
                } else {
                    price <= self.charge_price_threshold && soc < (1.0 - reserve_soc)
                };
                let should_discharge = if was_discharging {
                    price >= self.discharge_price_threshold - deadband && soc > *reserve_soc
                } else if dwell_blocked && was_charging {
                    // Dwell forces staying in charge — suppress discharge evaluation.
                    false
                } else {
                    price >= self.discharge_price_threshold && soc > *reserve_soc
                };

                if dwell_blocked && was_charging && !should_charge {
                    // Dwell suppressed an action change away from charging.
                    self.dwell_blocked_count += 1.0;
                    tracing::warn!(
                        current_mode = "TimeOfUseOptimization:charge",
                        proposed = "idle/discharge",
                        dwell_remaining = effective_dwell - self.steps_since_mode_change(),
                        "BMS dwell timer suppressed TOU action change"
                    );
                    // Keep charging — re-instate the charge path.
                    if *solar_only_charging && env.electrical.actual_pv_w <= 0.0 {
                        self.emit(ControlSignal::GridConnect { connected: false }, out);
                        return self.assign_action("grid_disconnect:tou_solar_only");
                    }
                    self.emit(
                        ControlSignal::PowerSetpoint {
                            active_power_w: self.max_charge_w,
                            reactive_power_var: None,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    self.assign_action("tou:charge")
                } else if dwell_blocked && was_discharging && !should_discharge {
                    // Dwell suppressed an action change away from discharging.
                    self.dwell_blocked_count += 1.0;
                    tracing::warn!(
                        current_mode = "TimeOfUseOptimization:discharge",
                        proposed = "idle/charge",
                        dwell_remaining = effective_dwell - self.steps_since_mode_change(),
                        "BMS dwell timer suppressed TOU action change"
                    );
                    let clamped = self.clamp_discharge_for_export(
                        self.max_discharge_w,
                        env.electrical.actual_pv_w_or_fallback(),
                        env,
                    );
                    self.emit(
                        ControlSignal::PowerSetpoint {
                            active_power_w: -clamped,
                            reactive_power_var: None,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    self.assign_action("tou:discharge")
                } else if should_charge {
                    if *solar_only_charging && env.electrical.actual_pv_w <= 0.0 {
                        self.emit(ControlSignal::GridConnect { connected: false }, out);
                        return self.assign_action("grid_disconnect:tou_solar_only");
                    }
                    self.emit(
                        ControlSignal::PowerSetpoint {
                            active_power_w: self.max_charge_w,
                            reactive_power_var: None,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    self.assign_action("tou:charge")
                } else if should_discharge {
                    let clamped = self.clamp_discharge_for_export(
                        self.max_discharge_w,
                        env.electrical.actual_pv_w_or_fallback(),
                        env,
                    );
                    self.emit(
                        ControlSignal::PowerSetpoint {
                            active_power_w: -clamped,
                            reactive_power_var: None,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    self.assign_action("tou:discharge")
                } else {
                    self.assign_action("idle:tou")
                }
            }

            BmsMode::BackupReserve {
                target_soc,
                charge_from_grid,
                charge_rate_fraction,
                soc_deadband,
            } => {
                let Some(soc) = self.read_soc(env) else {
                    return self.assign_action("idle:no_soc");
                };
                let deadband = *soc_deadband;
                let was_charging = self.last_action.contains("backup:charge");

                let need_charge = if was_charging {
                    soc < *target_soc + deadband
                } else {
                    soc < *target_soc - deadband
                };

                if need_charge {
                    if !charge_from_grid && env.electrical.actual_pv_w <= 0.0 {
                        self.emit(ControlSignal::GridConnect { connected: false }, out);
                        return self.assign_action("grid_disconnect:backup_no_pv");
                    }
                    self.emit(
                        ControlSignal::SOCTarget {
                            target_soc: *target_soc,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    if *charge_rate_fraction < 1.0 {
                        self.emit(
                            ControlSignal::ChargePowerLimit {
                                max_charge_w: Some(charge_rate_fraction * self.max_charge_w),
                            },
                            out,
                        );
                    }
                    self.assign_action("backup:charge")
                } else {
                    self.assign_action("idle:backup_at_target")
                }
            }

            BmsMode::DemandResponse {
                base_mode,
                dr_discharge_rate,
                min_soc_during_dr,
                dr_deactivation_multiplier,
                min_duration_steps,
            } => {
                let price = env.price_signal.electricity_price.unwrap_or(0.0);
                let dr_active = self.is_dr_active(env, price, *dr_deactivation_multiplier);
                let effective_dwell = min_duration_steps.unwrap_or(self.min_dwell_steps);

                // Suppress DR deactivation if within dwell time.
                let force_active = self.dr_active
                    && !dr_active
                    && effective_dwell > 0
                    && self.steps_since_mode_change() < effective_dwell;

                if dr_active || force_active {
                    if force_active {
                        self.dwell_blocked_count += 1.0;
                        tracing::warn!(
                            current_mode = "DemandResponse",
                            proposed = "inactive",
                            dwell_remaining = effective_dwell - self.steps_since_mode_change(),
                            "BMS dwell timer suppressed DemandResponse deactivation"
                        );
                    }
                    self.dr_active = true;
                    let Some(soc) = self.read_soc(env) else {
                        return self.assign_action("idle:no_soc");
                    };
                    if soc > *min_soc_during_dr {
                        let raw = dr_discharge_rate * self.max_discharge_w;
                        let clamped = self.clamp_discharge_for_export(
                            raw,
                            env.electrical.actual_pv_w_or_fallback(),
                            env,
                        );
                        self.emit(
                            ControlSignal::PowerSetpoint {
                                active_power_w: -clamped,
                                reactive_power_var: None,
                                min_soc: None,
                                max_soc: None,
                            },
                            out,
                        );
                        self.assign_action("dr:discharge")
                    } else {
                        self.assign_action("dr:soc_too_low")
                    }
                } else {
                    self.dr_active = false;
                    self.evaluate_mode(base_mode, env, out)
                }
            }

            BmsMode::Scheduled { windows } => {
                let now = env.civil_time();
                let weekday = now.weekday();
                let minute_of_day = (now.hour() * 60 + now.minute()) as u16;

                if let Some(window) = find_matching_window(windows, weekday, minute_of_day) {
                    match &window.action {
                        BmsAction::Charge { rate_fraction } => {
                            self.emit(
                                ControlSignal::PowerSetpoint {
                                    active_power_w: rate_fraction * self.max_charge_w,
                                    reactive_power_var: None,
                                    min_soc: None,
                                    max_soc: None,
                                },
                                out,
                            );
                            self.assign_action("scheduled:charge")
                        }
                        BmsAction::Discharge { rate_fraction } => {
                            let raw = rate_fraction * self.max_discharge_w;
                            let clamped = self.clamp_discharge_for_export(
                                raw,
                                env.electrical.actual_pv_w_or_fallback(),
                                env,
                            );
                            self.emit(
                                ControlSignal::PowerSetpoint {
                                    active_power_w: -clamped,
                                    reactive_power_var: None,
                                    min_soc: None,
                                    max_soc: None,
                                },
                                out,
                            );
                            self.assign_action("scheduled:discharge")
                        }
                        BmsAction::Idle => self.assign_action("scheduled:idle"),
                        BmsAction::Hold { target_soc } => {
                            self.emit(
                                ControlSignal::SOCTarget {
                                    target_soc: *target_soc,
                                    min_soc: None,
                                    max_soc: None,
                                },
                                out,
                            );
                            self.assign_action("scheduled:hold")
                        }
                    }
                } else {
                    self.assign_action("idle:no_window")
                }
            }

            BmsMode::StormWatch {
                target_soc,
                trigger,
                base_mode,
                min_duration_steps,
            } => {
                let active = match trigger {
                    StormWatchTrigger::ManualEnable => true,
                    StormWatchTrigger::WeatherSignal {
                        wind_speed_threshold_m_s,
                        wind_speed_deactivation_threshold_m_s,
                    } => {
                        let deactivation = if *wind_speed_deactivation_threshold_m_s > 0.0 {
                            *wind_speed_deactivation_threshold_m_s
                        } else {
                            wind_speed_threshold_m_s * 0.9
                        };
                        if self.storm_watch_active {
                            env.weather.wind_speed_m_s >= deactivation
                        } else {
                            env.weather.wind_speed_m_s > *wind_speed_threshold_m_s
                        }
                    }
                };

                let effective_dwell = min_duration_steps.unwrap_or(self.min_dwell_steps);

                // Suppress storm watch deactivation if within dwell time.
                let force_active = self.storm_watch_active
                    && !active
                    && effective_dwell > 0
                    && self.steps_since_mode_change() < effective_dwell;

                if active || force_active {
                    if force_active {
                        self.dwell_blocked_count += 1.0;
                        tracing::warn!(
                            current_mode = "StormWatch",
                            proposed = "inactive",
                            dwell_remaining = effective_dwell - self.steps_since_mode_change(),
                            "BMS dwell timer suppressed StormWatch deactivation"
                        );
                    }
                    self.storm_watch_active = true;
                    self.emit(
                        ControlSignal::SOCTarget {
                            target_soc: *target_soc,
                            min_soc: None,
                            max_soc: None,
                        },
                        out,
                    );
                    self.assign_action("storm_watch:active")
                } else {
                    self.storm_watch_active = false;
                    self.evaluate_mode(base_mode, env, out)
                }
            }
        }
    }

    fn ensure_daily_prices(&mut self, env: &EnvironmentState) {
        let day_ordinal0 = env.civil_time().ordinal0();
        if day_ordinal0 == self.current_day_ordinal0 {
            return;
        }

        let Some(prices) = &self.price_schedule else {
            return;
        };

        let day_of_year = day_ordinal0 as usize;
        let start = day_of_year * self.steps_per_day;
        let end = (start + self.steps_per_day).min(prices.len());

        if start >= prices.len() || start >= end {
            return;
        }

        let today_prices = &prices[start..end];
        let sum: f64 = today_prices.iter().sum();
        self.daily_avg_price = sum / today_prices.len() as f64;
        self.current_day_ordinal0 = day_ordinal0;
    }

    fn recompute_tou_thresholds(
        &mut self,
        env: &EnvironmentState,
        charge_percentile: f64,
        discharge_percentile: f64,
    ) {
        self.ensure_daily_prices(env);

        let Some(prices) = &self.price_schedule else {
            return;
        };

        let day_of_year = env.civil_time().ordinal0() as usize;
        let start = day_of_year * self.steps_per_day;
        let end = (start + self.steps_per_day).min(prices.len());

        if start >= prices.len() || start >= end {
            return;
        }

        let today_prices = &prices[start..end];
        self.charge_price_threshold = compute_percentile(today_prices, charge_percentile);
        self.discharge_price_threshold = compute_percentile(today_prices, discharge_percentile);
    }

    fn is_dr_active(
        &mut self,
        env: &EnvironmentState,
        current_price: f64,
        dr_deactivation_multiplier: f64,
    ) -> bool {
        self.ensure_daily_prices(env);

        if self.price_schedule.is_none() {
            return false;
        }

        if self.daily_avg_price <= 0.0 {
            return false;
        }

        if self.dr_active {
            let deactivation = if dr_deactivation_multiplier > 0.0 {
                dr_deactivation_multiplier
            } else {
                2.0
            };
            current_price > deactivation * self.daily_avg_price
        } else {
            current_price > 2.0 * self.daily_avg_price
        }
    }

    /// Re-evaluate SelfConsumption decision with actual (not prior-step) PV.
    fn reevaluate_self_consumption(
        &mut self,
        pv_w: f64,
        env: &EnvironmentState,
        policy: SelfConsumptionPolicy,
        out: &mut Vec<DispatchRequest>,
    ) {
        let Some(soc) = self.read_soc(env) else {
            return;
        };
        let load = env.electrical.base_load_w;
        let surplus = pv_w - load;

        // If solar-only and actual PV is zero, disconnect from grid.
        // This handles the case where stale PV was positive (grid connected)
        // but actual PV is now zero — the battery should stop importing.
        let force_solar_only = matches!(self.grid_export_rule, GridExportRule::Disabled);
        let effective_solar_only = policy.solar_only_charging || force_solar_only;

        if effective_solar_only && pv_w <= 0.0 {
            // No real PV: disconnect from grid regardless of last_action.
            self.emit(ControlSignal::GridConnect { connected: false }, out);
            self.assign_action("grid_disconnect:solar_only");
            return;
        }

        // Re-connect grid if PV is back and we were previously forced off.
        if effective_solar_only && pv_w > 0.0 && self.last_action.contains("grid_disconnect") {
            self.emit(ControlSignal::GridConnect { connected: true }, out);
            self.assign_action("self_consumption:grid_reconnected");
            return;
        }

        match classify_self_consumption(surplus, soc, &policy, &self.last_action) {
            SelfConsumptionDecision::Charge => {
                // The action's string is written only at the transition:
                // when the guard's test already holds, `last_action` is
                // exactly the string this branch writes ("self_consumption:
                // charge" is the only string `is_last_action_charging`
                // matches), so reassigning it every step refreshed the same
                // content and paid a fresh `String` per charging step.
                if !self.is_last_action_charging() {
                    self.emit_self_consumption_charge(&policy, out);
                    self.assign_action("self_consumption:charge");
                }
            }
            SelfConsumptionDecision::Discharge => {
                if !self.is_last_action_discharging() {
                    self.emit_self_consumption_discharge(surplus, pv_w, env, out);
                    self.assign_action("self_consumption:discharge");
                }
            }
            SelfConsumptionDecision::Idle => {
                if self.is_last_action_charging() || self.is_last_action_discharging() {
                    self.emit(
                        ControlSignal::SelfConsumption {
                            enabled: false,
                            solar_only_charging: false,
                        },
                        out,
                    );
                    self.assign_action("idle:self_consumption");
                }
            }
        }
    }

    /// Re-evaluate BackupReserve (no grid charging) with actual PV.
    fn reevaluate_backup_no_grid(
        &mut self,
        pv_w: f64,
        _env: &EnvironmentState,
        out: &mut Vec<DispatchRequest>,
    ) {
        // Stale PV was zero → grid was disconnected. Actual PV is positive
        // → reconnect so the battery can charge from solar.
        if pv_w > 0.0 && self.last_action.contains("grid_disconnect") {
            self.emit(ControlSignal::GridConnect { connected: true }, out);
            self.last_action = "backup:grid_reconnected".into();
        }
        // Stale PV was positive (grid connected) but actual PV is zero
        // and charge_from_grid is false → disconnect.
        if pv_w <= 0.0 && !self.last_action.contains("grid_disconnect") {
            self.emit(ControlSignal::GridConnect { connected: false }, out);
            self.last_action = "grid_disconnect:backup_no_pv".into();
        }
    }

    /// Re-evaluate TimeOfUseOptimization (solar-only) with actual PV.
    fn reevaluate_tou_solar_only(
        &mut self,
        pv_w: f64,
        _env: &EnvironmentState,
        out: &mut Vec<DispatchRequest>,
    ) {
        if pv_w > 0.0 && self.last_action.contains("grid_disconnect") {
            self.emit(ControlSignal::GridConnect { connected: true }, out);
            self.last_action = "tou:grid_reconnected".into();
        }
        if pv_w <= 0.0 && !self.last_action.contains("grid_disconnect") {
            self.emit(ControlSignal::GridConnect { connected: false }, out);
            self.last_action = "grid_disconnect:tou_solar_only".into();
        }
    }

    /// Re-evaluate the given mode (potentially nested) using actual-step PV data.
    ///
    /// Dispatches to the correct leaf re-evaluator (`reevaluate_self_consumption`,
    /// `reevaluate_backup_no_grid`, `reevaluate_tou_solar_only`) for PV-dependent
    /// leaf modes. For composite modes (`DemandResponse`, `StormWatch`), checks
    /// whether the outer mode is active and, if inactive, recurses into the base
    /// mode so that SelfConsumption (or equivalent) decisions use actual PV.
    ///
    /// Non-PV-dependent modes are a no-op.
    fn adjust_for_pv_in_mode(
        &mut self,
        pv_w: f64,
        env: &EnvironmentState,
        mode: &BmsMode,
        out: &mut Vec<DispatchRequest>,
    ) {
        match mode {
            BmsMode::SelfConsumption {
                min_soc,
                max_soc,
                solar_only_charging,
                surplus_deadband_w,
            } => {
                // The payload is W (SI), passed through with no conversion.
                self.reevaluate_self_consumption(
                    pv_w,
                    env,
                    SelfConsumptionPolicy {
                        min_soc: *min_soc,
                        max_soc: *max_soc,
                        solar_only_charging: *solar_only_charging,
                        surplus_deadband_w: *surplus_deadband_w,
                    },
                    out,
                );
            }
            BmsMode::BackupReserve {
                charge_from_grid: false,
                ..
            } => {
                self.reevaluate_backup_no_grid(pv_w, env, out);
            }
            BmsMode::TimeOfUseOptimization {
                solar_only_charging: true,
                ..
            } => {
                self.reevaluate_tou_solar_only(pv_w, env, out);
            }
            BmsMode::DemandResponse {
                base_mode,
                dr_deactivation_multiplier,
                ..
            } if Self::recurse_pv_dependent(base_mode) => {
                let price = env.price_signal.electricity_price.unwrap_or(0.0);
                let dr_active = self.is_dr_active(env, price, *dr_deactivation_multiplier);
                if !dr_active {
                    self.adjust_for_pv_in_mode(pv_w, env, base_mode, out);
                }
            }
            BmsMode::StormWatch {
                trigger, base_mode, ..
            } if Self::recurse_pv_dependent(base_mode) => {
                let sw_active = match trigger {
                    StormWatchTrigger::ManualEnable => true,
                    StormWatchTrigger::WeatherSignal {
                        wind_speed_threshold_m_s,
                        wind_speed_deactivation_threshold_m_s,
                    } => {
                        let deactivation = if *wind_speed_deactivation_threshold_m_s > 0.0 {
                            *wind_speed_deactivation_threshold_m_s
                        } else {
                            wind_speed_threshold_m_s * 0.9
                        };
                        if self.storm_watch_active {
                            env.weather.wind_speed_m_s >= deactivation
                        } else {
                            env.weather.wind_speed_m_s > *wind_speed_threshold_m_s
                        }
                    }
                };
                if !sw_active {
                    self.adjust_for_pv_in_mode(pv_w, env, base_mode, out);
                }
            }
            _ => { /* PV-independent mode: no re-evaluation needed */ }
        }
    }

    /// Returns true if the BMS mode (potentially nested) depends on real-time PV.
    fn recurse_pv_dependent(mode: &BmsMode) -> bool {
        match mode {
            BmsMode::SelfConsumption { .. } => true,
            BmsMode::BackupReserve {
                charge_from_grid: false,
                ..
            }
            | BmsMode::TimeOfUseOptimization {
                solar_only_charging: true,
                ..
            } => true,
            BmsMode::DemandResponse { base_mode, .. } => Self::recurse_pv_dependent(base_mode),
            BmsMode::StormWatch { base_mode, .. } => Self::recurse_pv_dependent(base_mode),
            _ => false,
        }
    }

    /// Returns true if `last_action` indicates the BMS decided to charge.
    /// Uses colon-prefixed matching to distinguish `:charge` from `:discharge`.
    fn is_last_action_charging(&self) -> bool {
        self.last_action.contains(":charge")
    }

    /// Returns true if `last_action` indicates the BMS decided to discharge.
    fn is_last_action_discharging(&self) -> bool {
        self.last_action.contains(":discharge")
    }

    fn steps_since_mode_change(&self) -> usize {
        self.step_count - self.current_mode_entered_step
    }
}

/// Serializable snapshot of BatteryManagementActor mutable runtime state for checkpointing.
#[derive(Serialize, Deserialize)]
struct BmsSnapshot {
    current_day_ordinal0: u32,
    daily_avg_price: f64,
    charge_price_threshold: f64,
    discharge_price_threshold: f64,
    last_action: String,
    storm_watch_active: bool,
    dr_active: bool,
    step_count: usize,
    current_mode_entered_step: usize,
    dwell_blocked_count: f64,
}

impl Actor for BatteryManagementActor {
    fn name(&self) -> &str {
        &self.name
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn dispatch_targets(&self) -> &[ActorTarget] {
        std::slice::from_ref(&self.battery)
    }

    fn validate_equipment(&self, equipment: &[ActorEquipment<'_>]) -> Result<(), HaresError> {
        if matches!(self.bms_mode, BmsMode::Manual) {
            return Ok(());
        }
        let touches_sub_bus = |equipment: &ActorEquipment<'_>| {
            !equipment.electrical_bus_id.is_main()
                || equipment
                    .backed_buses
                    .is_some_and(|scope| scope.iter().any(|bus| !bus.is_main()))
        };
        let battery_name = match &self.battery.target {
            DispatchTarget::ByName(name) => name,
            DispatchTarget::ByEndUse(_) => return Ok(()),
        };
        let battery = equipment
            .iter()
            .find(|equipment| equipment.descriptor.name.as_str() == battery_name.as_ref());
        if battery.is_some_and(|battery| battery.bypass_mode) {
            return Err(HaresError::Equipment(format!(
                "battery '{battery_name}' is an inline bypass UPS with automatic BMS mode from \
                 actor '{}': a pass-through UPS must use Manual control without an automatic \
                 external BMS",
                self.name,
            )));
        }
        if !equipment.iter().any(touches_sub_bus) {
            return Ok(());
        }
        let Some(battery) = battery else {
            // An actor registered before its equipment retains the documented
            // no-feedback mode. The joining roster change validates the target.
            return Ok(());
        };
        if touches_sub_bus(battery) || battery.backed_buses.is_none() {
            return Err(HaresError::Equipment(format!(
                "battery '{battery_name}' serves a sub-bus with an automatic BMS mode from \
                 actor '{}': a bus-scoped controller does not exist yet; use Manual control, \
                 or explicitly scope the battery to MAIN before attaching automatic control",
                self.name,
            )));
        }
        Ok(())
    }

    fn resolve_equipment_id(&mut self, equipment_id_by_name: &HashMap<String, EquipmentId>) {
        let battery_name = match &self.battery.target {
            DispatchTarget::ByName(n) => n.as_ref(),
            DispatchTarget::ByEndUse(_) => return,
        };
        self.equipment_id = match equipment_id_by_name.get(battery_name) {
            Some(id) => Some(*id),
            None => {
                tracing::warn!(
                    equipment = %battery_name,
                    actor = "BatteryManagementActor",
                    "Equipment name not found in registry — actor will operate without SOC feedback"
                );
                None
            }
        };
    }

    fn decide(&mut self, env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        self.step_count += 1;
        let mode = std::mem::take(&mut self.bms_mode);
        // The toggle is the evaluation's own answer: an action assignment
        // fires only when the content differs (the assignments go
        // through `assign_action`), so "an assignment fired" is exactly
        // the string-changed test the per-step clone made.
        let toggled = self.evaluate_mode(&mode, env, out);
        self.bms_mode = mode;

        // Populate telemetry: bms_action uses a numeric code from last_action.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.bms_action,
            "bms_action",
            bms_action_code(&self.last_action),
        );
        // Why: unwrap_or(0.0) fires only when equipment_core has no entry
        // for this battery — the BMS enters idle:no_soc and never dispatches,
        // so the 0.0 sentinel ("unavailable") cannot drive a wrong action.
        let soc = self.read_soc(env).unwrap_or(0.0);
        self.telemetry
            .set_existing_cached(&mut self.telemetry_cache.soc, "soc", soc);
        let pv_stale = env.electrical.actual_pv_w_or_fallback();
        self.telemetry
            .set_existing_cached(&mut self.telemetry_cache.pv_kw, "pv_kw", pv_stale);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.bms_pv_stale_kw,
            "bms_pv_stale_kw",
            pv_stale,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.load_kw,
            "load_kw",
            env.electrical.base_load_w,
        );
        if toggled {
            self.current_mode_entered_step = self.step_count;
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.bms_toggled,
            "bms_toggled",
            if toggled { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.bms_dwell_blocked,
            "bms_dwell_blocked",
            self.dwell_blocked_count,
        );
    }

    fn adjust_for_pv(&mut self, pv_w: f64, env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.bms_pv_actual_kw,
            "bms_pv_actual_kw",
            pv_w,
        );

        // Re-evaluate PV-dependent modes with actual-step PV data.
        // Non-PV-dependent and active composite modes are no-ops.
        let mode = std::mem::take(&mut self.bms_mode);
        self.adjust_for_pv_in_mode(pv_w, env, &mode, out);
        self.bms_mode = mode;
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        let snap = BmsSnapshot {
            current_day_ordinal0: self.current_day_ordinal0,
            daily_avg_price: self.daily_avg_price,
            charge_price_threshold: self.charge_price_threshold,
            discharge_price_threshold: self.discharge_price_threshold,
            last_action: self.last_action.clone(),
            storm_watch_active: self.storm_watch_active,
            dr_active: self.dr_active,
            step_count: self.step_count,
            current_mode_entered_step: self.current_mode_entered_step,
            dwell_blocked_count: self.dwell_blocked_count,
        };
        postcard::to_allocvec(&snap)
            .map_err(|e| HaresError::Io(format!("BatteryManagementActor save_state: {e}")))
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), HaresError> {
        if data.is_empty() {
            return Ok(());
        }
        let snap: BmsSnapshot = postcard::from_bytes(data)
            .map_err(|e| HaresError::Io(format!("BatteryManagementActor load_state: {e}")))?;
        self.current_day_ordinal0 = snap.current_day_ordinal0;
        self.daily_avg_price = snap.daily_avg_price;
        self.charge_price_threshold = snap.charge_price_threshold;
        self.discharge_price_threshold = snap.discharge_price_threshold;
        self.last_action = snap.last_action;
        self.storm_watch_active = snap.storm_watch_active;
        self.dr_active = snap.dr_active;
        self.step_count = snap.step_count;
        self.current_mode_entered_step = snap.current_mode_entered_step;
        self.dwell_blocked_count = snap.dwell_blocked_count;
        Ok(())
    }
}

fn find_matching_window(
    windows: &[BmsScheduleWindow],
    weekday: chrono::Weekday,
    minute_of_day: u16,
) -> Option<&BmsScheduleWindow> {
    windows
        .iter()
        .find(|w| w.time_window.contains(weekday, minute_of_day))
}

fn compute_percentile(prices: &[f64], percentile: f64) -> f64 {
    if prices.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = prices.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((percentile * (sorted.len() - 1) as f64).round() as usize).min(sorted.len() - 1);
    sorted[idx]
}

/// Maps `last_action` string to a numeric code for telemetry.
/// 0=idle, 1=charge, 2=discharge, 3=grid_disconnect, 4=reconnect, 5=storm_watch, -1=unknown.
fn bms_action_code(action: &str) -> f64 {
    if action.contains("discharge") {
        2.0
    } else if action.contains("charge") {
        1.0
    } else if action.contains("grid_disconnect") {
        3.0
    } else if action.contains("reconnect") {
        4.0
    } else if action.contains("storm_watch") {
        5.0
    } else if action.contains("idle") {
        0.0
    } else {
        -1.0
    }
}

#[cfg(test)]
mod tests {
    use hares_types::{
        BmsScheduleWindow, BmsTimeWindow, CoreOutput, CoreState, DayFilter, ElectricalSummary,
        EquipmentId, PriceSignal, Soc, WeatherState,
    };

    use super::*;
    use crate::actor::testing::TestEnvBuilder;

    /// [`bms`] with a caller-chosen price schedule.
    fn bms_priced(bms_mode: BmsMode, price_schedule: Option<Arc<[f64]>>) -> BatteryManagementActor {
        bms_priced_with(bms_mode, GridExportRule::Unrestricted, price_schedule)
    }

    /// [`bms`] with caller-chosen export rule and price schedule.
    fn bms_priced_with(
        bms_mode: BmsMode,
        grid_export_rule: GridExportRule,
        price_schedule: Option<Arc<[f64]>>,
    ) -> BatteryManagementActor {
        BatteryManagementActor::new(
            "bat1",
            BmsParams {
                bms_mode,
                grid_export_rule,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                price_schedule,
                steps_per_day: 24,
                min_dwell_steps: 0,
            },
        )
    }

    /// A `BatteryManagementActor` on "bat1" with the common test parameters
    /// (unrestricted export, 5 kW charge/discharge, no price schedule, 24
    /// steps/day) and the given mode.
    fn bms(bms_mode: BmsMode) -> BatteryManagementActor {
        bms_with(bms_mode, GridExportRule::Unrestricted)
    }

    /// [`bms`] with a caller-chosen export rule.
    fn bms_with(bms_mode: BmsMode, grid_export_rule: GridExportRule) -> BatteryManagementActor {
        BatteryManagementActor::new(
            "bat1",
            BmsParams {
                bms_mode,
                grid_export_rule,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                price_schedule: None,
                steps_per_day: 24,
                min_dwell_steps: 0,
            },
        )
    }

    fn set_soc(
        actor: &mut BatteryManagementActor,
        env: &mut EnvironmentState,
        battery_name: &str,
        soc: f64,
    ) {
        let id = EquipmentId(1);
        let mut id_by_name = std::collections::HashMap::new();
        id_by_name.insert(battery_name.to_string(), id);
        actor.resolve_equipment_id(&id_by_name);
        env.equipment_core.insert(
            id,
            CoreOutput {
                state: CoreState {
                    soc: Some(Soc::try_from(soc).expect("valid test soc")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }

    #[test]
    fn bms_manual_no_dispatch() {
        let mut actor = bms(BmsMode::Manual);
        let env = TestEnvBuilder::new().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn bms_missing_equipment_core_entry_is_graceful() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut id_by_name = std::collections::HashMap::new();
        id_by_name.insert("bat1".to_string(), EquipmentId(1));
        actor.resolve_equipment_id(&id_by_name);

        let env = TestEnvBuilder::new().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(
            out.is_empty(),
            "missing equipment_core entry must not panic or emit invalid control"
        );
        assert_eq!(actor.last_action(), "idle:no_soc");
    }

    #[test]
    fn bms_self_consumption_pv_surplus_charges() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(out[0].priority, PriorityTier::Schedule);
    }

    #[test]
    fn bms_self_consumption_deficit_discharges() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                base_load_w: 4000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => {
                assert!(*enabled);
                assert!(!solar_only_charging);
            }
            other => panic!("expected SelfConsumption, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_solar_only_blocks_grid() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: true,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::GridConnect { connected: false }
        ));
    }

    #[test]
    fn bms_tou_low_price_charges() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(3)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.05),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(*active_power_w > 0.0);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_tou_high_price_discharges() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(*active_power_w < 0.0);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_tou_respects_reserve_soc() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.15);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_backup_reserve_charges_to_target() {
        let mut actor = bms(BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: 0.5,
            soc_deadband: 0.0,
        });

        let mut env = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env, "bat1", 0.3);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 2);
        match &out[0].signal {
            ControlSignal::SOCTarget {
                target_soc,
                max_soc,
                ..
            } => {
                assert!((target_soc - 0.8).abs() < 1e-9);
                assert_eq!(*max_soc, None);
            }
            other => panic!("expected SOCTarget, got {other:?}"),
        }
        match &out[1].signal {
            ControlSignal::ChargePowerLimit { max_charge_w } => {
                assert!((max_charge_w.expect("charge cap") - 2500.0).abs() < 1e-9);
            }
            other => panic!("expected ChargePowerLimit, got {other:?}"),
        }
    }

    #[test]
    fn bms_backup_reserve_idle_above_target() {
        let mut actor = bms(BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: 0.5,
            soc_deadband: 0.0,
        });

        let mut env = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env, "bat1", 0.9);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_demand_response_active() {
        let prices: Vec<f64> = vec![0.10; 24];
        let mut actor = bms_priced(
            BmsMode::DemandResponse {
                base_mode: Box::new(BmsMode::Manual),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.50),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.6);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((*active_power_w - (-0.8 * 5000.0)).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_demand_response_delegates_to_base() {
        let prices: Vec<f64> = vec![0.10; 24];
        let mut actor = bms_priced(
            BmsMode::DemandResponse {
                base_mode: Box::new(BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                }),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
    }

    #[test]
    fn bms_scheduled_charge_window() {
        let mut actor = bms(BmsMode::Scheduled {
            windows: vec![BmsScheduleWindow {
                time_window: BmsTimeWindow {
                    day: DayFilter::Any,
                    start_minute: 0,
                    end_minute: 1440,
                },
                action: BmsAction::Charge { rate_fraction: 0.5 },
            }],
        });

        let env = TestEnvBuilder::new().hour(6).build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((*active_power_w - 2500.0).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    /// The scheduled-window lookup reads the civil clock: at 23:00 standard
    /// the 23:00-24:00 window matches; a +1 h DST offset makes the civil
    /// hour 0, so the 00:00-01:00 window matches instead.
    #[test]
    fn bms_scheduled_window_follows_the_civil_clock() {
        let mut actor = bms(BmsMode::Scheduled {
            windows: vec![
                BmsScheduleWindow {
                    time_window: BmsTimeWindow {
                        day: DayFilter::Weekdays,
                        start_minute: 23 * 60,
                        end_minute: 24 * 60,
                    },
                    action: BmsAction::Charge { rate_fraction: 0.5 },
                },
                BmsScheduleWindow {
                    time_window: BmsTimeWindow {
                        day: DayFilter::Weekends,
                        start_minute: 0,
                        end_minute: 60,
                    },
                    action: BmsAction::Charge {
                        rate_fraction: 0.25,
                    },
                },
            ],
        });

        let mut env = TestEnvBuilder::new().date(2026, 1, 30).hour(23).build();
        let charge_w =
            |actor: &mut BatteryManagementActor, env: &EnvironmentState| -> Option<f64> {
                let mut out = Vec::new();
                actor.decide(env, &mut out);
                out.first().and_then(|req| match &req.signal {
                    ControlSignal::PowerSetpoint { active_power_w, .. } => Some(*active_power_w),
                    _ => None,
                })
            };

        assert_eq!(charge_w(&mut actor, &env), Some(2500.0));
        env.dst_offset_secs = 3600;
        assert_eq!(
            charge_w(&mut actor, &env),
            Some(1250.0),
            "the civil hour 0 window must drive the dispatch"
        );
    }

    #[test]
    fn bms_scheduled_no_matching_window() {
        let mut actor = bms(BmsMode::Scheduled {
            windows: vec![BmsScheduleWindow {
                time_window: BmsTimeWindow {
                    day: DayFilter::Weekends,
                    start_minute: 0,
                    end_minute: 360,
                },
                action: BmsAction::Charge { rate_fraction: 1.0 },
            }],
        });

        // 2026-01-05 is a Monday (weekday), so weekend window won't match
        let env = TestEnvBuilder::new().date(2026, 1, 5).hour(3).build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_storm_watch_active_full_charge() {
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::ManualEnable,
            base_mode: Box::new(BmsMode::Manual),
            min_duration_steps: None,
        });

        let env = TestEnvBuilder::new().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SOCTarget { target_soc, .. } => {
                assert!((*target_soc - 1.0).abs() < 1e-9);
            }
            other => panic!("expected SOCTarget, got {other:?}"),
        }
    }

    #[test]
    fn bms_storm_watch_weather_signal_high_wind_activates() {
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 25.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::Manual),
            min_duration_steps: None,
        });

        let env = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 30.0,
                ..Default::default()
            })
            .build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));
    }

    #[test]
    fn bms_storm_watch_inactive_delegates() {
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 25.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.95,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            }),
            min_duration_steps: None,
        });

        let mut env = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 5.0,
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
    }

    #[test]
    fn bms_tou_threshold_recomputed_only_on_day_boundary() {
        let prices: Vec<f64> = (0..48).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(3)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.05),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        let charge_threshold_after_first = actor.charge_price_threshold;
        let discharge_threshold_after_first = actor.discharge_price_threshold;

        // Second call same day: thresholds unchanged
        out.clear();
        actor.decide(&env, &mut out);

        assert!((actor.charge_price_threshold - charge_threshold_after_first).abs() < 1e-15,);
        assert!((actor.discharge_price_threshold - discharge_threshold_after_first).abs() < 1e-15,);
    }

    /// The TOU day lookup reads the civil clock: at 23:00 standard on
    /// 2026-01-01 the day's prices drive the thresholds; a +1 h DST offset
    /// makes the civil date 2026-01-02, whose prices drive them instead.
    #[test]
    fn bms_tou_day_lookup_follows_the_civil_clock() {
        let tou = || BmsMode::TimeOfUseOptimization {
            reserve_soc: 0.2,
            charge_threshold_percentile: 0.25,
            discharge_threshold_percentile: 0.75,
            solar_only_charging: false,
            price_deadband: 0.0,
            min_duration_steps: None,
        };
        let mut prices = vec![0.05_f64; 24];
        prices.extend(std::iter::repeat_n(0.30, 24));
        let prices: Arc<[f64]> = prices.into();

        let mut standard = bms_priced(tou(), Some(Arc::clone(&prices)));
        let mut env = TestEnvBuilder::new().date(2026, 1, 1).hour(23).build();
        set_soc(&mut standard, &mut env, "bat1", 0.5);
        standard.decide(&env, &mut Vec::new());
        assert_eq!(standard.charge_price_threshold, 0.05);
        assert!((standard.daily_avg_price - 0.05).abs() < 1e-15);

        let mut civil = bms_priced(tou(), Some(prices));
        set_soc(&mut civil, &mut env, "bat1", 0.5);
        env.dst_offset_secs = 3600;
        civil.decide(&env, &mut Vec::new());
        assert_eq!(
            civil.charge_price_threshold, 0.30,
            "the civil 2026-01-02 prices must drive the thresholds"
        );
        assert!(
            (civil.daily_avg_price - 0.30).abs() < 1e-15,
            "the civil 2026-01-02 prices must drive the daily average"
        );
    }

    /// A manager rebuilt with new prices takes over its predecessor's state
    /// but recomputes the current day's thresholds from its own prices on
    /// its next decision, not at the next midnight.
    #[test]
    fn take_over_recomputes_the_day_thresholds_from_the_new_prices() {
        let tou = || BmsMode::TimeOfUseOptimization {
            reserve_soc: 0.2,
            charge_threshold_percentile: 0.25,
            discharge_threshold_percentile: 0.75,
            solar_only_charging: false,
            price_deadband: 0.0,
            min_duration_steps: None,
        };
        let prices: Vec<f64> = (0..48).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let tripled: Vec<f64> = prices.iter().map(|p| p * 3.0).collect();
        let manager = |prices: &[f64]| {
            bms_priced_with(tou(), GridExportRule::Unrestricted, Some(prices.into()))
        };
        let mut env = TestEnvBuilder::new().hour(3).build();
        let mut predecessor = manager(&prices);
        set_soc(&mut predecessor, &mut env, "bat1", 0.5);
        predecessor.decide(&env, &mut Vec::new());

        let mut rebuilt = manager(&tripled);
        rebuilt.take_over(&predecessor).expect("take over");
        set_soc(&mut rebuilt, &mut env, "bat1", 0.5);
        rebuilt.decide(&env, &mut Vec::new());

        assert_eq!(
            rebuilt.charge_price_threshold,
            compute_percentile(&tripled[..24], 0.25)
        );
        assert_eq!(
            rebuilt.discharge_price_threshold,
            compute_percentile(&tripled[..24], 0.75)
        );
    }

    #[test]
    fn bms_tou_soc_at_reserve_does_not_discharge() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.2);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_self_consumption_soc_at_min_does_not_discharge() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                base_load_w: 4000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.1);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_backup_reserve_soc_at_target_idles() {
        let mut actor = bms(BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: 1.0,
            soc_deadband: 0.0,
        });

        let mut env = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn bms_no_soc_telemetry_emits_nothing() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert!(out.is_empty());
        assert_eq!(actor.last_action(), "idle:no_soc");
    }

    #[test]
    fn bms_tou_solar_only_blocks_grid_charging() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: true,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        let mut env = TestEnvBuilder::new()
            .hour(3)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.05),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::GridConnect { connected: false }
        ));
    }

    #[test]
    fn compute_percentile_empty_returns_zero() {
        assert_eq!(compute_percentile(&[], 0.5), 0.0);
    }

    #[test]
    fn bms_last_action_tracks_decisions() {
        let mut actor = bms(BmsMode::Manual);
        let env = TestEnvBuilder::new().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "idle");
    }

    #[test]
    fn bms_disabled_export_clamps_discharge_to_home_load() {
        // Battery wants to discharge 5 kW, but home load is only 2 kW.
        // With Disabled export rule, discharge should be clamped to 2 kW.
        let prices = vec![0.10_f64; 24];
        let mut actor = bms_priced_with(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.1,
                charge_threshold_percentile: 0.3,
                discharge_threshold_percentile: 0.7,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            GridExportRule::Disabled,
            Some(Arc::from(prices.as_slice())),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                base_load_w: 2000.0,
                pv_generation_w: 0.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                // Clamped to home load: -2.0 kW (not -5.0)
                assert!(
                    (*active_power_w + 2000.0).abs() < 1e-10,
                    "discharge should be clamped to home load (2 kW), got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_disabled_export_allows_full_discharge_when_load_exceeds() {
        // Home load 8 kW > max discharge 5 kW → no clamping needed.
        let prices = vec![0.10_f64; 24];
        let mut actor = bms_priced_with(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.1,
                charge_threshold_percentile: 0.3,
                discharge_threshold_percentile: 0.7,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            GridExportRule::Disabled,
            Some(Arc::from(prices.as_slice())),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                base_load_w: 8000.0,
                pv_generation_w: 0.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                // Full discharge allowed: load exceeds battery capacity.
                assert!(
                    (*active_power_w + 5000.0).abs() < 1e-10,
                    "discharge should be full 5 kW when load exceeds, got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_unrestricted_export_no_clamping() {
        // Unrestricted: full 5 kW discharge regardless of home load.
        let prices = vec![0.10_f64; 24];
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.1,
                charge_threshold_percentile: 0.3,
                discharge_threshold_percentile: 0.7,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(Arc::from(prices.as_slice())),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                base_load_w: 1000.0,
                pv_generation_w: 0.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (*active_power_w + 5000.0).abs() < 1e-10,
                    "unrestricted discharge should be full 5 kW, got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_solar_only_export_allows_load_plus_pv() {
        // SolarOnly: discharge clamped to home load + PV generation.
        // Home load 2 kW, PV 1 kW → max discharge 3 kW.
        let prices = vec![0.10_f64; 24];
        let mut actor = bms_priced_with(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.1,
                charge_threshold_percentile: 0.3,
                discharge_threshold_percentile: 0.7,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            GridExportRule::SolarOnly,
            Some(Arc::from(prices.as_slice())),
        );

        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                base_load_w: 2000.0,
                pv_generation_w: 1000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (*active_power_w + 3000.0).abs() < 1e-10,
                    "SolarOnly discharge should be clamped to load+PV (3 kW), got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_disabled_export_clamps_discharge() {
        // SelfConsumption + Disabled: deficit is 3 kW (load 5, PV 2).
        // Raw discharge = min(deficit=3, max_discharge=5) = 3 kW.
        // Export clamp = min(3, load=5) = 3 kW. Deficit is the binding constraint.
        let mut actor = bms_with(
            BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.9,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            GridExportRule::Disabled,
        );

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 2000.0,
                base_load_w: 5000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                // Deficit is 3 kW, in W. With Disabled export, clamped to
                // min(3, 5) kW = 3000 W.
                assert!(
                    (*active_power_w + 3000.0).abs() < 1e-10,
                    "self_consumption+disabled discharge should be 3000 W (deficit), got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint for Disabled export, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_disabled_export_clamps_to_load_when_no_pv() {
        // SelfConsumption + Disabled: PV=0, load=2, max_discharge=5.
        // Deficit = 2 kW. Clamped to min(2, 2) = 2. (load only, no export)
        let mut actor = bms_with(
            BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.9,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            GridExportRule::Disabled,
        );

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (*active_power_w + 2000.0).abs() < 1e-10,
                    "discharge should match load (2 kW), got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_unrestricted_uses_self_consumption_signal() {
        // SelfConsumption + Unrestricted: should emit SelfConsumption signal (not PowerSetpoint)
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.9,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                base_load_w: 3000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(
            matches!(out[0].signal, ControlSignal::SelfConsumption { .. }),
            "unrestricted self-consumption should emit SelfConsumption signal, got {:?}",
            out[0].signal
        );
    }

    #[test]
    fn bms_self_consumption_solar_only_clamps_to_load_plus_pv() {
        // SelfConsumption + SolarOnly: load=4, PV=1, max_discharge=5.
        // Deficit = 3 kW. SolarOnly max = load + PV = 5.
        // raw_discharge = min(3, 5) = 3. clamped = min(3, 5) = 3.
        // Here the deficit is the binding constraint, not the export rule.
        let mut actor = bms_with(
            BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.9,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            GridExportRule::SolarOnly,
        );

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                base_load_w: 4000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (*active_power_w + 3000.0).abs() < 1e-10,
                    "SolarOnly self-consumption discharge should be 3 kW (deficit), got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint for SolarOnly, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_disabled_export_clamp_is_binding() {
        // Test where the export clamp is the binding constraint, not the deficit.
        // SelfConsumption + Disabled: load=1, PV=0, max_discharge=5.
        // Deficit = 1 kW. raw_discharge = min(1, 5) = 1.
        // Export clamp (Disabled) = min(1, load=1) = 1. Both align.
        // Now set max_discharge=0.5 so hardware cap binds:
        let mut actor = BatteryManagementActor::new(
            "bat1",
            BmsParams {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.9,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: GridExportRule::Disabled,
                max_charge_w: 5000.0,
                max_discharge_w: 500.0, // max_discharge_w is small
                price_schedule: None,
                steps_per_day: 24,
                min_dwell_steps: 0,
            },
        );

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                base_load_w: 3000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.8);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                // deficit=3, but max_discharge=0.5 → hardware cap binds.
                assert!(
                    (*active_power_w + 500.0).abs() < 1e-10,
                    "hardware cap (0.5 kW) should be binding, got {}",
                    active_power_w
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_disabled_forces_solar_only_charging() {
        // SelfConsumption + Disabled + surplus: battery should charge from PV only,
        // not grid, even when solar_only_charging is false in the BmsMode config.
        let mut actor = BatteryManagementActor::new(
            "bat1",
            BmsParams {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.9,
                    solar_only_charging: false, // user says allow grid charging
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: GridExportRule::Disabled, // but export rule says no grid interaction
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                price_schedule: None,
                steps_per_day: 24,
                min_dwell_steps: 0,
            },
        );

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                base_load_w: 2000.0, // surplus = 2 kW
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.3);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SelfConsumption {
                solar_only_charging,
                ..
            } => {
                assert!(
                    *solar_only_charging,
                    "GridExportRule::Disabled should force solar_only_charging=true"
                );
            }
            other => panic!("expected SelfConsumption signal, got {other:?}"),
        }
    }

    #[test]
    fn bms_self_consumption_unrestricted_respects_user_solar_only_false() {
        // Unrestricted: user's solar_only_charging=false should be preserved.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.9,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });

        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.3);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SelfConsumption {
                solar_only_charging,
                ..
            } => {
                assert!(
                    !solar_only_charging,
                    "Unrestricted should preserve user's solar_only_charging=false"
                );
            }
            other => panic!("expected SelfConsumption signal, got {other:?}"),
        }
    }

    #[test]
    fn bms_storm_watch_custom_threshold_triggers_and_does_not_trigger() {
        let make_actor = || {
            bms(BmsMode::StormWatch {
                target_soc: 1.0,
                trigger: StormWatchTrigger::WeatherSignal {
                    wind_speed_threshold_m_s: 20.0,
                    wind_speed_deactivation_threshold_m_s: 0.0,
                },
                base_mode: Box::new(BmsMode::Manual),
                min_duration_steps: None,
            })
        };

        // 22 m/s exceeds 20 m/s threshold → storm watch activates
        let mut actor_above = make_actor();
        let env_above = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 22.0,
                ..Default::default()
            })
            .build();
        let mut out = Vec::new();
        actor_above.decide(&env_above, &mut out);
        assert_eq!(
            out.len(),
            1,
            "wind 22 m/s should trigger at threshold 20 m/s"
        );
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));

        // 18 m/s below 20 m/s threshold → delegates to base (Manual = no output)
        let mut actor_below = make_actor();
        let env_below = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 18.0,
                ..Default::default()
            })
            .build();
        let mut out = Vec::new();
        actor_below.decide(&env_below, &mut out);
        assert!(
            out.is_empty(),
            "wind 18 m/s should NOT trigger at threshold 20 m/s, got {} signals",
            out.len()
        );
    }

    #[test]
    fn resolve_equipment_id_missing_name_sets_equipment_id_to_none() {
        let mut actor = bms(BmsMode::Manual);
        let id_by_name: HashMap<String, EquipmentId> = HashMap::new();
        actor.resolve_equipment_id(&id_by_name);
        assert!(
            actor.equipment_id.is_none(),
            "equipment_id must be None when target name is not in the registry"
        );
    }

    #[test]
    fn resolve_equipment_id_found_name_sets_equipment_id() {
        let mut actor = bms(BmsMode::Manual);
        let mut id_by_name = HashMap::new();
        id_by_name.insert("bat1".to_string(), EquipmentId(42));
        actor.resolve_equipment_id(&id_by_name);
        assert_eq!(
            actor.equipment_id,
            Some(EquipmentId(42)),
            "equipment_id must match the registry entry"
        );
    }

    // ── actual-vs-forecast PV regression tests ──

    #[test]
    fn bms_self_consumption_uses_actual_pv_not_forecast() {
        // pv_generation_kw=10.0 (forecast), actual_pv_kw=3.0 (observed).
        // Load=5.0 → deficit = 5.0 - 3.0 = 2.0 → should discharge.
        // With forecast alone (10.0) there'd be surplus=5.0 → would charge.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 10000.0,
                actual_pv_w: 3000.0,
                base_load_w: 5000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.7);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => {
                assert!(*enabled);
                assert!(!solar_only_charging);
            }
            other => panic!("expected SelfConsumption, got {other:?}"),
        }
        assert_eq!(actor.last_action(), "self_consumption:discharge");
    }

    #[test]
    fn bms_self_consumption_solar_only_disconnects_when_actual_pv_is_zero() {
        // pv_generation_kw=5.0 (forecast), actual_pv_kw=0.0 (actual).
        // solar_only_charging=true → should grid-disconnect because actual PV is zero.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: true,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                actual_pv_w: 0.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::GridConnect { connected: false }
        ));
        assert_eq!(actor.last_action(), "grid_disconnect:solar_only");
    }

    #[test]
    fn bms_solar_only_export_uses_actual_pv() {
        // pv_generation_kw=10.0 (forecast), actual_pv_kw=2.0 (observed).
        // Load=4.0 → deficit = 4.0 - 2.0 = 2.0 → raw discharge = 2.0.
        // SolarOnly clamp: max = load + actual_pv = 4.0 + 2.0 = 6.0.
        // 2.0 < 6.0 → discharge passes clamp. With forecast PV alone
        // (10.0), there'd be surplus = 6.0 → would charge instead.
        let mut actor = bms_with(
            BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.95,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            GridExportRule::SolarOnly,
        );
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 10000.0,
                actual_pv_w: 2000.0,
                base_load_w: 4000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.7);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                // deficit=2.0 → raw discharge = 2.0, SolarOnly clamp load+actual=4+2=6.0 → 2.0
                assert!((*active_power_w + 2000.0).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    // ── adjust_for_pv re-evaluation tests ──

    /// The BMS's last-action write, the witness for the census's
    /// decision-path site: the self-consumption re-evaluation reassigned
    /// `last_action` (a fresh `String`) on EVERY charging and every
    /// discharging step, not only at the action's transition, one
    /// allocation per charging step. RED at the parent, GREEN when the
    /// reassignment moves inside the transition guard it already sits
    /// beside (the held string is the exact string the guard's test
    /// matches, so the held state's content is identical): zero on every
    /// charging step after the first.
    #[test]
    fn bms_last_action_write_is_allocation_free_while_the_action_holds() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 6000.0,
                actual_pv_w: 6000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        // The first charging step takes the action.
        actor.adjust_for_pv(6000.0, &env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");
        let _ = bms_last_action_site();

        // Holding the same charging action allocates nothing.
        for _ in 0..4 {
            out.clear();
            actor.adjust_for_pv(6000.0, &env, &mut out);
            assert_eq!(actor.last_action(), "self_consumption:charge");
        }
        let total = bms_last_action_site();
        assert_eq!(
            total, 0,
            "the BMS's last-action write allocated {total} times over the \
             4 charging steps after the first"
        );
    }

    #[test]
    fn adjust_for_pv_stale_surplus_actual_deficit_switches_to_discharge() {
        // Stale PV=4 kW, load=2 kW → surplus=+2 → decide() charges.
        // Actual PV=1 kW, load=2 kW → deficit=-1 → adjust_for_pv should discharge.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        // decide() with stale PV → charge (surplus=2)
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // adjust_for_pv with actual PV=1 → deficit=-1 → discharge
        out.clear();
        actor.adjust_for_pv(1000.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:discharge");
    }

    #[test]
    fn adjust_for_pv_stale_deficit_actual_surplus_switches_to_charge() {
        // Stale PV=1 kW, load=4 kW → deficit=-3 → decide() discharges.
        // Actual PV=6 kW, load=4 kW → surplus=+2 → adjust_for_pv should charge.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                actual_pv_w: 1000.0,
                base_load_w: 4000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        // decide() with stale PV → discharge (deficit=-3)
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(actor.last_action(), "self_consumption:discharge");

        // adjust_for_pv with actual PV=6 → surplus=+2 → charge
        out.clear();
        actor.adjust_for_pv(6000.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");
    }

    #[test]
    fn adjust_for_pv_surplus_unchanged_no_re_emit() {
        // Stale PV=4 kW, load=2 kW → surplus=+2 → decide() charges.
        // Actual PV=4.1 kW, load=2 kW → surplus still positive → no re-emit needed.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        out.clear();
        actor.adjust_for_pv(4100.0, &env, &mut out);
        assert!(
            out.is_empty(),
            "re-evaluation should not re-emit when surplus direction is unchanged"
        );
    }

    #[test]
    fn adjust_for_pv_zero_pv_high_load_idles_when_already_acting() {
        // Stale PV=4 kW, load=2 kW → decide() charges.
        // Actual PV=2 kW, load=2 kW → surplus=0, was_charging, deadband=0.0.
        // With hysteresis: surplus >= -deadband → stays charging (no idle).
        // To trigger idle, use surplus that crosses below the exit threshold.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // Actual PV=2.0 kW, load=2 kW → surplus = 0.
        // With deadband=0.0 and was_charging: surplus >= 0.0 stays charging.
        out.clear();
        actor.adjust_for_pv(2000.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "surplus=0 with deadband=0.0 stays charging (hysteresis)"
        );

        // Actual PV=1.0 kW, load=2 kW → surplus = -1.0.
        // Surplus < -deadband (0.0) → should switch to discharge.
        out.clear();
        actor.adjust_for_pv(1000.0, &env, &mut out);
        assert!(!out.is_empty(), "should emit when switching to discharge");
        assert_eq!(actor.last_action(), "self_consumption:discharge");
    }

    #[test]
    fn adjust_for_pv_full_rated_pv_no_re_eval_for_charging() {
        // Stale PV=0, load=5 → deficit=-5 → decide() may idle or discharge.
        // Actual PV=10 kW (full-rated), load=5 → surplus=+5 → should charge.
        // Batter max_charge_w=5000, so PV=10 kW exceeds it but that's fine.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                actual_pv_w: 0.0,
                base_load_w: 5000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.3);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:discharge");

        // adjust_for_pv with full-rated PV → surplus=+5 → charge
        out.clear();
        actor.adjust_for_pv(10000.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");
    }

    #[test]
    fn adjust_for_pv_solar_only_actual_pv_zero_disconnects() {
        // Stale PV=3 kW (solar_only), actual PV=0 → should disconnect grid.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: true,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 3000.0,
                actual_pv_w: 3000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // Actual PV=0, solar_only → disconnect
        out.clear();
        actor.adjust_for_pv(0.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::GridConnect { connected: false }
        ));
        assert_eq!(actor.last_action(), "grid_disconnect:solar_only");
    }

    #[test]
    fn adjust_for_pv_solar_only_actual_pv_restored_reconnects() {
        // Stale PV=0, solar_only → decide() disconnected grid.
        // Actual PV=5 → should reconnect grid.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: true,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                actual_pv_w: 0.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "grid_disconnect:solar_only");

        // Actual PV=5 → reconnect
        out.clear();
        actor.adjust_for_pv(5000.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::GridConnect { connected: true }
        ));
    }

    #[test]
    fn adjust_for_pv_manual_mode_no_op() {
        // Manual mode never emits in decide or adjust_for_pv.
        let mut actor = bms(BmsMode::Manual);
        let env = TestEnvBuilder::new().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert!(out.is_empty());

        out.clear();
        actor.adjust_for_pv(10000.0, &env, &mut out);
        assert!(out.is_empty(), "Manual mode should not react to PV");
    }

    #[test]
    fn adjust_for_pv_telemetry_populated() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        let stale = actor
            .telemetry()
            .unwrap()
            .get("bms_pv_stale_kw")
            .unwrap_or(-1.0);
        // The held value is W (SI) under the kW reporting name.
        assert!(
            (stale - 4000.0).abs() < 1e-9,
            "bms_pv_stale_kw should be 4000 W, got {stale}"
        );

        out.clear();
        actor.adjust_for_pv(7000.0, &env, &mut out);
        let actual = actor
            .telemetry()
            .unwrap()
            .get("bms_pv_actual_kw")
            .unwrap_or(-1.0);
        assert!(
            (actual - 7000.0).abs() < 1e-9,
            "bms_pv_actual_kw should be 7000 W, got {actual}"
        );
    }

    #[test]
    fn adjust_for_pv_stale_zero_actual_surplus_starts_charging() {
        // Stale PV=0 (night), load=2 → decide() may idle or discharge.
        // Actual PV=5 → adjust_for_pv should initiate charge.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 0.0,
                actual_pv_w: 0.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        // With PV=0 and load=2, deficit → discharge
        assert_eq!(actor.last_action(), "self_consumption:discharge");

        // Actual PV=5, load=2 → surplus=+3 → charge
        out.clear();
        actor.adjust_for_pv(5000.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");
    }

    #[test]
    fn adjust_for_pv_dr_inactive_re_evaluates_base_with_actual_pv() {
        // DemandResponse with a PV-dependent base (SelfConsumption).
        // When DR is inactive, the base mode should be re-evaluated with
        // actual-step PV — not re-read from the stale env.
        let prices: Vec<f64> = vec![0.10; 24];
        let mut actor = bms_priced(
            BmsMode::DemandResponse {
                base_mode: Box::new(BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                }),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );

        // Stale PV=4, load=2 → surplus=2 → decide() charges via base SelfConsumption.
        let mut env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // Actual PV=0 → deficit=-2 → should switch to discharge.
        out.clear();
        actor.adjust_for_pv(0.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(
            matches!(
                out[0].signal,
                ControlSignal::SelfConsumption { enabled: true, .. }
            ),
            "expected SelfConsumption discharge signal, got {:?}",
            out[0].signal
        );
        assert_eq!(actor.last_action(), "self_consumption:discharge");
    }

    #[test]
    fn adjust_for_pv_storm_watch_inactive_re_evaluates_base_with_actual_pv() {
        // StormWatch with a PV-dependent base (SelfConsumption).
        // When StormWatch is inactive (wind below threshold), the base mode
        // should be re-evaluated with actual-step PV.
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 25.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.95,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            }),
            min_duration_steps: None,
        });

        // Wind below threshold → storm watch inactive → delegates to SelfConsumption.
        // Stale PV=4, load=2 → surplus=2 → decide() charges.
        let mut env = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 5.0,
                ..Default::default()
            })
            .with_electrical(ElectricalSummary {
                pv_generation_w: 4000.0,
                actual_pv_w: 4000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        ));
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // Actual PV=0 → deficit=-2 → should switch to discharge.
        out.clear();
        actor.adjust_for_pv(0.0, &env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(
            matches!(
                out[0].signal,
                ControlSignal::SelfConsumption { enabled: true, .. }
            ),
            "expected SelfConsumption discharge signal, got {:?}",
            out[0].signal
        );
        assert_eq!(actor.last_action(), "self_consumption:discharge");
    }

    #[test]
    fn adjust_for_pv_respects_surplus_deadband_does_not_toggle_within_deadband() {
        // Regression: the re-evaluate path (`adjust_for_pv` → `reevaluate_self_consumption`)
        // must apply the same deadband hysteresis as the main `evaluate_mode` path.
        // Without this fix, actual PV that oscillates within the deadband zone causes
        // charge/discharge toggling on every step.
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        // decide() with surplus=0.0 W -> idle (0.0 not > 500 W deadband)
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 2000.0,
                actual_pv_w: 2000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "idle:self_consumption");

        // adjust_for_pv: surplus=+400 W (within 500 W deadband) -> must stay idle
        // (old code: surplus > 0.0 would have triggered charge; the bypass bug)
        out.clear();
        actor.adjust_for_pv(2400.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus +400 W within 500 W deadband must stay idle"
        );

        // adjust_for_pv: surplus=-400 W (within 500 W deadband) -> must stay idle
        out.clear();
        actor.adjust_for_pv(1600.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus -400 W within 500 W deadband must stay idle"
        );

        // adjust_for_pv: surplus=+1000 W (above 500 W deadband) -> should charge
        out.clear();
        actor.adjust_for_pv(3000.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "surplus +1000 W above 500 W deadband should charge"
        );

        // adjust_for_pv: surplus drops to +200 W (within hysteresis band but was_charging)
        // -> should stay charging (surplus >= -500 W deadband)
        out.clear();
        actor.adjust_for_pv(2200.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "was_charging should stay charging (surplus +200 W >= -500 W deadband)"
        );

        // adjust_for_pv: surplus=-600 W (below -500 W deadband) -> switch to discharge
        out.clear();
        actor.adjust_for_pv(1400.0, &env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:discharge",
            "surplus -600 W below -500 W deadband should discharge"
        );
    }

    #[test]
    fn adjust_for_pv_discharge_honors_export_rule_with_actual_pv() {
        // The re-evaluation discharge branch is the only place a
        // GridExportRule-clamped PowerSetpoint is emitted from the passed
        // current-step PV rather than the stale PV in `env`. Stale PV is
        // +4000 W (so decide() charges); actual PV drops to 1000 W against a
        // 2000 W load, giving a 1000 W deficit. For all in-contract
        // pv_w >= 0 the deficit binds before the export clamp, so this pins
        // branch selection and the deficit magnitude derived from the passed
        // pv_w, not the clamp's pv_w operand.
        for grid_export_rule in [GridExportRule::Disabled, GridExportRule::SolarOnly] {
            let mut actor = bms_with(
                BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule,
            );
            let mut env = TestEnvBuilder::new()
                .with_electrical(ElectricalSummary {
                    pv_generation_w: 4000.0,
                    actual_pv_w: 4000.0,
                    base_load_w: 2000.0,
                    ..Default::default()
                })
                .build();
            set_soc(&mut actor, &mut env, "bat1", 0.5);

            let mut out = Vec::new();
            actor.decide(&env, &mut out);
            assert_eq!(actor.last_action(), "self_consumption:charge");

            out.clear();
            actor.adjust_for_pv(1000.0, &env, &mut out);
            assert_eq!(actor.last_action(), "self_consumption:discharge");
            match out.as_slice() {
                [
                    DispatchRequest {
                        signal: ControlSignal::PowerSetpoint { active_power_w, .. },
                        ..
                    },
                ] => assert!(
                    (*active_power_w + 1000.0).abs() < 1e-10,
                    "{grid_export_rule:?}: discharge should be -1000 W (deficit from passed pv_w), got {active_power_w}"
                ),
                other => panic!(
                    "{grid_export_rule:?}: expected one PowerSetpoint for the export-clamped discharge, got {other:?}"
                ),
            }
        }
    }

    #[test]
    fn bms_action_code_correct_for_all_reachable_actions() {
        // Code 0: idle
        assert_eq!(bms_action_code("idle"), 0.0);
        assert_eq!(bms_action_code("idle:no_soc"), 0.0);
        assert_eq!(bms_action_code("idle:self_consumption"), 0.0);
        assert_eq!(bms_action_code("idle:backup_at_target"), 0.0);
        assert_eq!(bms_action_code("idle:tou"), 0.0);
        assert_eq!(bms_action_code("idle:no_window"), 0.0);
        assert_eq!(bms_action_code("scheduled:idle"), 0.0);

        // Code 1: charge
        assert_eq!(bms_action_code("self_consumption:charge"), 1.0);
        assert_eq!(bms_action_code("tou:charge"), 1.0);
        assert_eq!(bms_action_code("scheduled:charge"), 1.0);
        assert_eq!(bms_action_code("backup:charge"), 1.0);

        // Code 2: discharge (must return 2, not 1 — substring bug verification)
        assert_eq!(bms_action_code("self_consumption:discharge"), 2.0);
        assert_eq!(bms_action_code("tou:discharge"), 2.0);
        assert_eq!(bms_action_code("scheduled:discharge"), 2.0);
        assert_eq!(bms_action_code("dr:discharge"), 2.0);

        // Code 3: grid_disconnect
        assert_eq!(bms_action_code("grid_disconnect:solar_only"), 3.0);
        assert_eq!(bms_action_code("grid_disconnect:tou_solar_only"), 3.0);
        assert_eq!(bms_action_code("grid_disconnect:backup_no_pv"), 3.0);

        // Code 4: reconnect
        assert_eq!(bms_action_code("self_consumption:grid_reconnected"), 4.0);
        assert_eq!(bms_action_code("backup:grid_reconnected"), 4.0);
        assert_eq!(bms_action_code("tou:grid_reconnected"), 4.0);

        // Code 5: storm_watch
        assert_eq!(bms_action_code("storm_watch:active"), 5.0);

        // Code -1: unknown
        assert_eq!(bms_action_code("dr:soc_too_low"), -1.0);
        assert_eq!(bms_action_code("scheduled:hold"), -1.0);
    }

    #[test]
    fn save_state_load_state_round_trip_preserves_to_thresholds() {
        let prices: Vec<f64> = (0..24).map(|h| if h < 8 { 0.05 } else { 0.30 }).collect();
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );
        // Force state to a known non-default value
        actor.daily_avg_price = 0.15;
        actor.charge_price_threshold = 0.05;
        actor.discharge_price_threshold = 0.25;
        actor.current_day_ordinal0 = 42;
        actor.last_action = "idle:no_soc".to_string();

        let blob = actor.save_state().expect("save_state should succeed");
        assert!(
            !blob.is_empty(),
            "stateful actor must produce non-empty blob"
        );

        let mut restored = bms(BmsMode::TimeOfUseOptimization {
            reserve_soc: 0.2,
            charge_threshold_percentile: 0.25,
            discharge_threshold_percentile: 0.75,
            solar_only_charging: false,
            price_deadband: 0.0,
            min_duration_steps: None,
        });
        restored
            .load_state(&blob)
            .expect("load_state should succeed");

        assert_eq!(restored.current_day_ordinal0, 42);
        assert!((restored.daily_avg_price - 0.15).abs() < 1e-12);
        assert!((restored.charge_price_threshold - 0.05).abs() < 1e-12);
        assert!((restored.discharge_price_threshold - 0.25).abs() < 1e-12);
        assert_eq!(restored.last_action, "idle:no_soc");
    }

    // ── hysteresis regression tests ──

    #[test]
    fn self_consumption_hysteresis_stays_charging_within_deadband() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        // Step 1: surplus = +3000 W > +500 W deadband -> enter charge
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // Step 2: surplus drops to +200 W, still within deadband (>= -500 W)
        // Should stay charging because we were charging.
        let mut env2 = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 3000.0,
                base_load_w: 2800.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env2, "bat1", 0.5);
        out.clear();
        actor.decide(&env2, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "should stay charging within deadband"
        );

        // Step 3: surplus drops below -deadband → should exit charge
        let mut env3 = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                base_load_w: 3000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env3, "bat1", 0.5);
        out.clear();
        actor.decide(&env3, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:discharge",
            "should switch to discharge when surplus < -deadband"
        );
    }

    #[test]
    fn decide_self_consumption_respects_surplus_deadband_in_watts() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        let make_env = |actor: &mut BatteryManagementActor, pv_w: f64| {
            let mut env = TestEnvBuilder::new()
                .with_electrical(ElectricalSummary {
                    pv_generation_w: pv_w,
                    actual_pv_w: pv_w,
                    base_load_w: 2000.0,
                    ..Default::default()
                })
                .build();
            set_soc(actor, &mut env, "bat1", 0.5);
            env
        };

        let mut out = Vec::new();

        // From idle, +200 W surplus is inside the 500 W deadband -> must stay idle.
        let env = make_env(&mut actor, 2200.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus +200 W within 500 W deadband must stay idle"
        );
        assert!(
            out.is_empty(),
            "no control signal expected while idle inside deadband, got {out:?}"
        );

        // From idle, -200 W deficit is inside the 500 W deadband -> must stay idle.
        out.clear();
        let env = make_env(&mut actor, 1800.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus -200 W within 500 W deadband must stay idle"
        );
        assert!(
            out.is_empty(),
            "no control signal expected while idle inside negative deadband, got {out:?}"
        );

        // Exact negative boundary (-500 W) uses strict `<` -> must stay idle.
        out.clear();
        let env = make_env(&mut actor, 1500.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus -500 W at exact negative deadband boundary must stay idle"
        );
        assert!(out.is_empty());

        // Exact positive boundary (+500 W) uses strict `>` -> must stay idle.
        out.clear();
        let env = make_env(&mut actor, 2500.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "surplus +500 W at exact deadband boundary must stay idle"
        );
        assert!(out.is_empty());

        // Above +deadband (+600 W > 500 W) -> enters charge.
        out.clear();
        let env = make_env(&mut actor, 2600.0);
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");
        assert!(
            matches!(
                out.as_slice(),
                [DispatchRequest {
                    signal: ControlSignal::SelfConsumption {
                        enabled: true,
                        solar_only_charging: false,
                    },
                    ..
                }]
            ),
            "expected SelfConsumption charge signal, got {out:?}"
        );

        // Hysteresis while charging: -200 W >= -500 W -> stays charging.
        out.clear();
        let env = make_env(&mut actor, 1800.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "while charging, surplus -200 W (>= -500 W) must hold charge"
        );
        assert!(
            matches!(
                out.as_slice(),
                [DispatchRequest {
                    signal: ControlSignal::SelfConsumption { enabled: true, .. },
                    ..
                }]
            ),
            "the primary decision pass must re-emit the held charge signal, got {out:?}"
        );

        // The exact charge-holding boundary (-500 W) is inclusive.
        out.clear();
        let env = make_env(&mut actor, 1500.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "while charging, surplus -500 W must hold charge at the inclusive boundary"
        );

        // Below -deadband (-600 W < -500 W) -> switches to discharge.
        out.clear();
        let env = make_env(&mut actor, 1400.0);
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:discharge");

        // Hysteresis while discharging: +200 W <= +500 W -> stays discharging.
        out.clear();
        let env = make_env(&mut actor, 2200.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:discharge",
            "while discharging, surplus +200 W (<= +500 W) must hold discharge"
        );

        // The exact discharge-holding boundary (+500 W) is inclusive.
        out.clear();
        let env = make_env(&mut actor, 2500.0);
        actor.decide(&env, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:discharge",
            "while discharging, surplus +500 W must hold discharge at the inclusive boundary"
        );

        // Above +deadband (+600 W > +500 W) -> switches back to charge.
        out.clear();
        let env = make_env(&mut actor, 2600.0);
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");
    }

    #[test]
    fn decide_and_adjust_for_pv_agree_on_surplus_deadband_in_watts() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        let make_env = |actor: &mut BatteryManagementActor, pv_w: f64| {
            let mut env = TestEnvBuilder::new()
                .with_electrical(ElectricalSummary {
                    pv_generation_w: pv_w,
                    actual_pv_w: pv_w,
                    base_load_w: 2000.0,
                    ..Default::default()
                })
                .build();
            set_soc(actor, &mut env, "bat1", 0.5);
            env
        };

        let mut out = Vec::new();

        // Step 1: both decide (+200 W) and adjust_for_pv (+300 W) stay inside 500 W deadband.
        let env1 = make_env(&mut actor, 2200.0);
        actor.decide(&env1, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "decide() must not spuriously activate charge on +200 W within 500 W deadband"
        );
        assert!(out.is_empty());

        out.clear();
        actor.adjust_for_pv(2300.0, &env1, &mut out);
        assert_eq!(
            actor.last_action(),
            "idle:self_consumption",
            "adjust_for_pv() must remain idle on +300 W within 500 W deadband"
        );
        assert!(out.is_empty());

        // Step 2: decide (+600 W) enters charge; adjust_for_pv (-200 W) holds charge via hysteresis.
        out.clear();
        let env2 = make_env(&mut actor, 2600.0);
        actor.decide(&env2, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        out.clear();
        actor.adjust_for_pv(1800.0, &env2, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "adjust_for_pv() must hold charge at -200 W within -500 W hysteresis"
        );
        assert!(out.is_empty());

        // Step 3: decide (-200 W) holds charge; adjust_for_pv (-600 W) switches to discharge.
        out.clear();
        let env3 = make_env(&mut actor, 1800.0);
        actor.decide(&env3, &mut out);
        assert_eq!(
            actor.last_action(),
            "self_consumption:charge",
            "decide() must hold charge at -200 W within -500 W hysteresis"
        );

        out.clear();
        actor.adjust_for_pv(1400.0, &env3, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:discharge");
        assert!(
            matches!(
                out.as_slice(),
                [DispatchRequest {
                    signal: ControlSignal::SelfConsumption {
                        enabled: true,
                        solar_only_charging: false,
                    },
                    ..
                }]
            ),
            "expected discharge signal on transition below -500 W, got {out:?}"
        );
    }

    #[test]
    fn adjust_for_pv_without_soc_keeps_action_and_emits_nothing() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 2600.0,
                actual_pv_w: 2600.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        // A missing observation must not turn the held charge into a
        // discharge, even when actual PV would otherwise select one.
        let env_without_soc = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 1000.0,
                actual_pv_w: 1000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        out.clear();
        actor.adjust_for_pv(1000.0, &env_without_soc, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");
        assert!(out.is_empty());
    }

    #[test]
    fn adjust_for_pv_disables_self_consumption_when_charge_reaches_max_soc() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        });
        let make_env = |actor: &mut BatteryManagementActor, soc| {
            let mut env = TestEnvBuilder::new()
                .with_electrical(ElectricalSummary {
                    pv_generation_w: 2600.0,
                    actual_pv_w: 2600.0,
                    base_load_w: 2000.0,
                    ..Default::default()
                })
                .build();
            set_soc(actor, &mut env, "bat1", soc);
            env
        };

        let mut out = Vec::new();
        let env = make_env(&mut actor, 0.5);
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "self_consumption:charge");

        out.clear();
        let env_at_max = make_env(&mut actor, 0.95);
        actor.adjust_for_pv(2600.0, &env_at_max, &mut out);
        assert_eq!(actor.last_action(), "idle:self_consumption");
        assert!(
            matches!(
                out.as_slice(),
                [DispatchRequest {
                    signal: ControlSignal::SelfConsumption {
                        enabled: false,
                        solar_only_charging: false,
                    },
                    ..
                }]
            ),
            "leaving active charge must disable SelfConsumption, got {out:?}"
        );
    }

    #[test]
    fn self_consumption_held_discharge_never_emits_positive_charge_setpoint() {
        for grid_export_rule in [
            GridExportRule::Disabled,
            GridExportRule::SolarOnly,
            GridExportRule::Unrestricted,
        ] {
            let mut actor = bms_with(
                BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 500.0,
                },
                grid_export_rule,
            );
            let make_env = |actor: &mut BatteryManagementActor, pv_w: f64| {
                let mut env = TestEnvBuilder::new()
                    .with_electrical(ElectricalSummary {
                        pv_generation_w: pv_w,
                        actual_pv_w: pv_w,
                        base_load_w: 2000.0,
                        ..Default::default()
                    })
                    .build();
                set_soc(actor, &mut env, "bat1", 0.5);
                env
            };

            let mut out = Vec::new();

            // Enter discharge with a 600 W deficit (below -500 W deadband).
            let env_deficit = make_env(&mut actor, 1400.0);
            actor.decide(&env_deficit, &mut out);
            assert_eq!(actor.last_action(), "self_consumption:discharge");
            match grid_export_rule {
                GridExportRule::Disabled | GridExportRule::SolarOnly => match out.as_slice() {
                    [
                        DispatchRequest {
                            signal: ControlSignal::PowerSetpoint { active_power_w, .. },
                            ..
                        },
                    ] => assert!(
                        (*active_power_w + 600.0).abs() < 1e-10,
                        "{grid_export_rule:?}: expected -600 W discharge setpoint, got {active_power_w}"
                    ),
                    other => panic!(
                        "{grid_export_rule:?}: expected PowerSetpoint on deficit discharge, got {other:?}"
                    ),
                },
                GridExportRule::Unrestricted => assert!(
                    matches!(
                        out.as_slice(),
                        [DispatchRequest {
                            signal: ControlSignal::SelfConsumption {
                                enabled: true,
                                solar_only_charging: false,
                            },
                            ..
                        }]
                    ),
                    "Unrestricted: expected SelfConsumption signal on deficit discharge, got {out:?}"
                ),
            }

            // Hold discharge across zero surplus (0 W), positive surplus inside
            // the deadband (+200 W), and the inclusive hold boundary (+500 W).
            // Under export-restricted rules the setpoint must clamp to +0.0 W,
            // never inverting sign into a positive charge setpoint or -0.0 W.
            for pv_w in [2000.0, 2200.0, 2500.0] {
                out.clear();
                let env_hold = make_env(&mut actor, pv_w);
                actor.decide(&env_hold, &mut out);
                assert_eq!(
                    actor.last_action(),
                    "self_consumption:discharge",
                    "{grid_export_rule:?}, pv={pv_w} W: must hold discharge within deadband"
                );
                match grid_export_rule {
                    GridExportRule::Disabled | GridExportRule::SolarOnly => match out.as_slice() {
                        [
                            DispatchRequest {
                                signal: ControlSignal::PowerSetpoint { active_power_w, .. },
                                ..
                            },
                        ] => {
                            assert!(
                                *active_power_w <= 0.0,
                                "{grid_export_rule:?}, pv={pv_w} W: held discharge must not emit positive charge setpoint, got {active_power_w}"
                            );
                            assert_eq!(
                                active_power_w.to_bits(),
                                0.0_f64.to_bits(),
                                "{grid_export_rule:?}, pv={pv_w} W: held discharge at non-negative surplus must emit +0.0 W, got {active_power_w:?}"
                            );
                        }
                        other => panic!(
                            "{grid_export_rule:?}, pv={pv_w} W: expected PowerSetpoint on held discharge, got {other:?}"
                        ),
                    },
                    GridExportRule::Unrestricted => assert!(
                        matches!(
                            out.as_slice(),
                            [DispatchRequest {
                                signal: ControlSignal::SelfConsumption {
                                    enabled: true,
                                    solar_only_charging: false,
                                },
                                ..
                            }]
                        ),
                        "Unrestricted, pv={pv_w} W: expected SelfConsumption signal on held discharge, got {out:?}"
                    ),
                }
            }
        }
    }

    #[test]
    fn self_consumption_held_charge_emits_self_consumption_across_export_rules() {
        for grid_export_rule in [
            GridExportRule::Disabled,
            GridExportRule::SolarOnly,
            GridExportRule::Unrestricted,
        ] {
            let mut actor = bms_with(
                BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 500.0,
                },
                grid_export_rule,
            );
            let make_env = |actor: &mut BatteryManagementActor, pv_w: f64| {
                let mut env = TestEnvBuilder::new()
                    .with_electrical(ElectricalSummary {
                        pv_generation_w: pv_w,
                        actual_pv_w: pv_w,
                        base_load_w: 2000.0,
                        ..Default::default()
                    })
                    .build();
                set_soc(actor, &mut env, "bat1", 0.5);
                env
            };

            let expected_solar_only = matches!(grid_export_rule, GridExportRule::Disabled);
            let mut out = Vec::new();

            // Enter charge with a +600 W surplus (above +500 W deadband).
            let env_surplus = make_env(&mut actor, 2600.0);
            actor.decide(&env_surplus, &mut out);
            assert_eq!(actor.last_action(), "self_consumption:charge");
            assert!(
                matches!(
                    out.as_slice(),
                    [DispatchRequest {
                        signal: ControlSignal::SelfConsumption {
                            enabled: true,
                            solar_only_charging,
                        },
                        ..
                    }] if *solar_only_charging == expected_solar_only
                ),
                "{grid_export_rule:?}: expected SelfConsumption charge signal, got {out:?}"
            );

            // Hold charge across zero surplus (0 W), negative surplus inside
            // the deadband (-200 W), and the inclusive hold boundary (-500 W).
            // Charge always emits SelfConsumption rather than a signed
            // PowerSetpoint, with solar_only_charging forced under Disabled.
            for pv_w in [2000.0, 1800.0, 1500.0] {
                out.clear();
                let env_hold = make_env(&mut actor, pv_w);
                actor.decide(&env_hold, &mut out);
                assert_eq!(
                    actor.last_action(),
                    "self_consumption:charge",
                    "{grid_export_rule:?}, pv={pv_w} W: must hold charge within deadband"
                );
                assert!(
                    matches!(
                        out.as_slice(),
                        [DispatchRequest {
                            signal: ControlSignal::SelfConsumption {
                                enabled: true,
                                solar_only_charging,
                            },
                            ..
                        }] if *solar_only_charging == expected_solar_only
                    ),
                    "{grid_export_rule:?}, pv={pv_w} W: expected SelfConsumption signal on held charge, got {out:?}"
                );
            }
        }
    }

    #[test]
    fn tou_hysteresis_does_not_toggle_on_price_noise() {
        let prices: Vec<f64> = vec![
            0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30,
            0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30, 0.10, 0.30,
        ];
        let mut actor = bms_priced(
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: false,
                price_deadband: 0.05,
                min_duration_steps: None,
            },
            Some(prices.into()),
        );
        let mut env = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.30),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "tou:discharge");

        // Price fluctuates to 0.28 (still >= 0.25 - 0.05 = 0.20)
        // Should stay discharging.
        let mut env2 = TestEnvBuilder::new()
            .hour(14)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.28),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env2, "bat1", 0.5);
        out.clear();
        actor.decide(&env2, &mut out);
        assert_eq!(
            actor.last_action(),
            "tou:discharge",
            "should stay discharging within price deadband"
        );
    }

    #[test]
    fn storm_watch_schmitt_trigger_activates_and_deactivates_at_separate_thresholds() {
        let make_actor = || {
            bms(BmsMode::StormWatch {
                target_soc: 1.0,
                trigger: StormWatchTrigger::WeatherSignal {
                    wind_speed_threshold_m_s: 20.0,
                    wind_speed_deactivation_threshold_m_s: 15.0,
                },
                base_mode: Box::new(BmsMode::Manual),
                min_duration_steps: None,
            })
        };

        // Wind at 22 m/s: above activation threshold → active
        let mut actor = make_actor();
        let env1 = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 22.0,
                ..Default::default()
            })
            .build();
        let mut out = Vec::new();
        actor.decide(&env1, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));

        // Wind drops to 17 m/s: below activation (20) but above deactivation (15)
        // Should stay active (Schmitt trigger hysteresis).
        let env2 = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 17.0,
                ..Default::default()
            })
            .build();
        out.clear();
        actor.decide(&env2, &mut out);
        assert_eq!(
            out.len(),
            1,
            "should stay active above deactivation threshold"
        );

        // Wind drops to 12 m/s: below deactivation threshold → deactivate
        let env3 = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 12.0,
                ..Default::default()
            })
            .build();
        out.clear();
        actor.decide(&env3, &mut out);
        assert!(
            out.is_empty(),
            "should deactivate below deactivation threshold"
        );
    }

    #[test]
    fn backup_reserve_hysteresis_starts_below_target_minus_deadband_stops_above_target_plus_deadband()
     {
        let mut actor = bms(BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: 1.0,
            soc_deadband: 0.05,
        });

        // SOC at 0.73 (0.8 - 0.05 = 0.75): below target - deadband → charge
        let mut env = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env, "bat1", 0.73);
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(actor.last_action(), "backup:charge");

        // SOC rises to 0.78 (still below target + deadband = 0.85) → keep charging
        let mut env2 = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env2, "bat1", 0.78);
        out.clear();
        actor.decide(&env2, &mut out);
        assert_eq!(
            actor.last_action(),
            "backup:charge",
            "should stay charging while soc is between target-deadband and target+deadband"
        );

        // SOC rises to 0.86 (> target + deadband = 0.85) → stop charging
        let mut env3 = TestEnvBuilder::new().build();
        set_soc(&mut actor, &mut env3, "bat1", 0.86);
        out.clear();
        actor.decide(&env3, &mut out);
        assert_eq!(actor.last_action(), "idle:backup_at_target");
    }

    #[test]
    fn bms_toggled_telemetry_set_on_action_change() {
        let mut actor = bms(BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        });
        let mut env = TestEnvBuilder::new()
            .with_electrical(ElectricalSummary {
                pv_generation_w: 5000.0,
                base_load_w: 2000.0,
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.5);

        // First step: action changes from "" to "self_consumption:charge" → toggled
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        let toggled_after_first = actor
            .telemetry()
            .unwrap()
            .get("bms_toggled")
            .unwrap_or(-1.0);
        assert!(
            (toggled_after_first - 1.0).abs() < 1e-9,
            "first step should be toggled"
        );

        // Second step: same surplus → same action → not toggled
        out.clear();
        actor.decide(&env, &mut out);
        let toggled_after_second = actor
            .telemetry()
            .unwrap()
            .get("bms_toggled")
            .unwrap_or(-1.0);
        assert!(
            (toggled_after_second - 0.0).abs() < 1e-9,
            "same action should not be toggled"
        );
    }

    #[test]
    fn bms_save_load_preserves_storm_watch_and_dr_state() {
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 20.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::Manual),
            min_duration_steps: None,
        });
        actor.storm_watch_active = true;
        actor.dr_active = true;

        let blob = actor.save_state().expect("save_state should succeed");
        let mut restored = bms(BmsMode::Manual);
        restored
            .load_state(&blob)
            .expect("load_state should succeed");
        assert!(restored.storm_watch_active);
        assert!(restored.dr_active);
    }

    // ── dwell-time enforcement tests ──

    #[test]
    fn demand_response_dwell_prevents_immediate_deactivation() {
        // DemandResponse with min_duration_steps=3: a price spike that lasts
        // 1 step should keep DR active for at least 3 steps.
        let prices: Vec<f64> = vec![0.10; 24];
        let mut actor = bms_priced(
            BmsMode::DemandResponse {
                base_mode: Box::new(BmsMode::Manual),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: Some(3),
            },
            Some(prices.into()),
        );

        // Step 1: price spike → DR activates.
        let mut env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.50),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env, "bat1", 0.6);
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::PowerSetpoint { .. }));
        assert!(actor.dr_active, "DR should be active after price spike");
        assert_eq!(actor.last_action(), "dr:discharge");

        // Step 2: price drops to normal — dwell should suppress deactivation.
        let mut env2 = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();
        set_soc(&mut actor, &mut env2, "bat1", 0.6);
        out.clear();
        actor.decide(&env2, &mut out);
        assert!(
            actor.dr_active,
            "DR should still be active at step 2 (dwell blocked)"
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::PowerSetpoint { .. }));

        // Step 3: dwell still not expired (3 steps since activation at step 1).
        out.clear();
        actor.decide(&env2, &mut out);
        assert!(
            actor.dr_active,
            "DR should still be active at step 3 (dwell blocked)"
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::PowerSetpoint { .. }));

        // Step 4: dwell expired — DR should deactivate and delegate to base.
        out.clear();
        actor.decide(&env2, &mut out);
        assert!(
            !actor.dr_active,
            "DR should be inactive at step 4 (dwell expired)"
        );
        // Base is Manual → no output.
        assert!(
            out.is_empty(),
            "DR deactivated should delegate to Manual (no output)"
        );

        // Verify telemetry tracked the blocked transitions.
        let blocked = actor
            .telemetry()
            .unwrap()
            .get("bms_dwell_blocked")
            .unwrap_or(-1.0);
        assert!(
            (blocked - 2.0).abs() < 1e-9,
            "bms_dwell_blocked should be 2 (suppressed at steps 2 and 3), got {blocked}"
        );
    }

    #[test]
    fn storm_watch_dwell_prevents_immediate_deactivation() {
        // StormWatch with min_duration_steps=3: a single-step wind gust
        // (wind above threshold for 1 step, then drops) should keep
        // storm watch active for at least 3 steps.
        let mut actor = bms(BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 25.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::Manual),
            min_duration_steps: Some(3),
        });

        // Step 1: high wind → storm watch activates.
        let env_high = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 30.0,
                ..Default::default()
            })
            .build();
        let mut out = Vec::new();
        actor.decide(&env_high, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));
        assert!(actor.storm_watch_active, "SW should be active at step 1");

        // Step 2: wind drops — dwell should suppress deactivation.
        let env_low = TestEnvBuilder::new()
            .with_weather(WeatherState {
                wind_speed_m_s: 5.0,
                ..Default::default()
            })
            .build();
        out.clear();
        actor.decide(&env_low, &mut out);
        assert!(
            actor.storm_watch_active,
            "SW should still be active at step 2 (dwell blocked)"
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));

        // Step 3: still within dwell.
        out.clear();
        actor.decide(&env_low, &mut out);
        assert!(
            actor.storm_watch_active,
            "SW should still be active at step 3 (dwell blocked)"
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].signal, ControlSignal::SOCTarget { .. }));

        // Step 4: dwell expired — storm watch should deactivate.
        out.clear();
        actor.decide(&env_low, &mut out);
        assert!(
            !actor.storm_watch_active,
            "SW should be inactive at step 4 (dwell expired)"
        );
        // Base is Manual → no output.
        assert!(out.is_empty());

        // Verify telemetry tracked the blocked transitions.
        let blocked = actor
            .telemetry()
            .unwrap()
            .get("bms_dwell_blocked")
            .unwrap_or(-1.0);
        assert!(
            (blocked - 2.0).abs() < 1e-9,
            "bms_dwell_blocked should be 2 (suppressed at steps 2 and 3), got {blocked}"
        );
    }
}
