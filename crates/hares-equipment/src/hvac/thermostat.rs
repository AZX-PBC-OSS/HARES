//! Thermostat types and FSM logic shared across HVAC equipment.

use chrono::{DateTime, FixedOffset};
use hares_physics::constants::{SETPOINT_PLAUSIBILITY_MAX_C, SETPOINT_PLAUSIBILITY_MIN_C};
use hares_types::{
    ControlSignal, EnvironmentState, HaresError, ScheduleColumnRemap, ScheduleSource,
    ThermostatAxes, ThermostatAxis, ThermostatBandClass, ZoneId, thermal_setpoint_band_c,
    validate_thermostat_band_c,
};
use serde::{Deserialize, Serialize};

pub(super) use hares_physics::constants::{
    COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C,
};
const MAX_CYCLE_TIME_S: f64 = 3600.0;

/// HVAC thermostat configuration shared across heating/cooling equipment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThermostatConfig {
    pub hysteresis_c: f64,
    pub cutout_ratio: f64,
    pub min_cycle_time_s: f64,
    pub use_ideal_capacity: bool,
    /// Fraction of `hysteresis_c` that offsets the turn-on and turn-off thresholds
    /// asymmetrically within the deadband.
    ///
    /// OCHRE HVAC.py line 222: `deadband_offset` defaults to 0.2.
    /// - turn_on  = setpoint − hvac_dir × hysteresis × (1 − offset)
    /// - turn_off = setpoint + hvac_dir × hysteresis × offset
    ///
    /// With offset=0.5 the thresholds are symmetric (standard hysteresis).
    /// With offset=0.2 (default) the setpoint sits near the top of the deadband
    /// for heating, matching lab measurements from OCHRE.
    ///
    /// Valid range: [0.0, 1.0]. Clamped on use; validated on init.
    pub deadband_offset: f64,
    /// The thermostat class `hysteresis_c` is held to: a cycling unit's
    /// thermostat, or an ideal controller with no band of its own.
    pub band_class: ThermostatBandClass,
}

impl Default for ThermostatConfig {
    fn default() -> Self {
        Self {
            hysteresis_c: 1.0,
            cutout_ratio: 0.0,
            min_cycle_time_s: 0.0,
            use_ideal_capacity: false,
            deadband_offset: 0.2,
            band_class: ThermostatBandClass::Cycling,
        }
    }
}

impl ThermostatConfig {
    /// The configured input the band comes from: an ideal unit's
    /// `deadband_c`, a cycling unit's `hysteresis_c`.
    fn band_field(&self) -> &'static str {
        match self.band_class {
            ThermostatBandClass::Ideal => "deadband_c",
            ThermostatBandClass::Cycling | ThermostatBandClass::Tank => "hysteresis_c",
        }
    }

    /// Checks a band for this thermostat's class.
    fn validate_band(&self, band_c: f64) -> crate::Result<()> {
        validate_thermostat_band_c(self.band_class, self.band_field(), band_c)
    }

    /// The minimum cooling-minus-heating separation that prevents simultaneous
    /// heating and cooling eligibility.
    ///
    /// With the threshold convention
    /// `turn_on = setpoint - dir*hysteresis*(1 - offset)` and
    /// `turn_off = setpoint + dir*hysteresis*offset`, the heating turn-off
    /// edge meets the cooling turn-on edge when
    /// `cooling - heating = (2*offset - 1)*hysteresis`. For
    /// `offset <= 0.5` that bound is non-positive, so any non-inverted pair
    /// prevents simultaneous heating and cooling eligibility and the minimum
    /// gap is zero; for `offset > 0.5` the pair must be separated by at least
    /// `(2*offset - 1)*hysteresis`.
    #[must_use]
    pub fn min_setpoint_gap_c(&self) -> f64 {
        if self.deadband_offset > 0.5 {
            (2.0 * self.deadband_offset - 1.0) * self.hysteresis_c
        } else {
            0.0
        }
    }

    pub fn validate(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        if !(0.0..=1.0).contains(&self.cutout_ratio) {
            return Err(HaresError::Equipment(format!(
                "cutout_ratio must be in [0.0, 1.0], got {}",
                self.cutout_ratio
            )));
        }
        self.validate_band(self.hysteresis_c)?;
        if !self.min_cycle_time_s.is_finite() || self.min_cycle_time_s < 0.0 {
            return Err(HaresError::Equipment(format!(
                "min_cycle_time_s must be finite and >= 0.0, got {}",
                self.min_cycle_time_s
            )));
        }
        if self.min_cycle_time_s > MAX_CYCLE_TIME_S {
            return Err(HaresError::Equipment(format!(
                "min_cycle_time_s ({}) exceeds maximum of {MAX_CYCLE_TIME_S}s",
                self.min_cycle_time_s
            )));
        }
        if self.min_cycle_time_s > 0.0 {
            let time_res_s = env.time_res.num_milliseconds() as f64 / 1000.0;
            if self.min_cycle_time_s < time_res_s {
                // A cycle time shorter than the timestep is meaningless -- clamp
                // it up so that coarse-resolution simulations (e.g. 15-min) work
                // without requiring the user to override every thermostat spec.
                self.min_cycle_time_s = time_res_s;
            }
        }
        if !self.deadband_offset.is_finite() || !(0.0..=1.0).contains(&self.deadband_offset) {
            return Err(HaresError::Equipment(format!(
                "deadband_offset must be in [0.0, 1.0], got {}",
                self.deadband_offset
            )));
        }
        Ok(())
    }
}

/// Thermostat finite-state mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThermostatMode {
    Heating,
    Cooling,
    #[default]
    Deadband,
}

/// Setpoint pair in Celsius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThermalSetpoints {
    pub heating_c: f64,
    pub cooling_c: f64,
}

impl ThermalSetpoints {
    /// The strict-inversion reconciliation of the OpenStudio-HPXML rule:
    /// when the cooling setpoint sits below the heating setpoint, both axes
    /// move to their midpoint; equal and non-inverted pairs return `None`.
    #[must_use]
    pub fn reconcile_inverted_to_midpoint(self) -> Option<Self> {
        if self.cooling_c < self.heating_c {
            let midpoint = 0.5 * (self.heating_c + self.cooling_c);
            Some(Self {
                heating_c: midpoint,
                cooling_c: midpoint,
            })
        } else {
            None
        }
    }

    /// Checks that the cooling-minus-heating separation is at least
    /// `min_gap_c` (the caller's [`ThermostatConfig::min_setpoint_gap_c`]
    /// or an explicit override band).
    pub fn validate_for_deadband(self, min_gap_c: f64) -> crate::Result<()> {
        if self.cooling_c - self.heating_c < min_gap_c {
            return Err(HaresError::Equipment(format!(
                "invalid setpoints: cooling-heating must be >= {min_gap_c}C, got {}",
                self.cooling_c - self.heating_c
            )));
        }
        Ok(())
    }

    pub fn reconcile_for_deadband(self, min_gap: f64) -> Self {
        let gap = self.cooling_c - self.heating_c;
        if gap < min_gap {
            let avg = 0.5 * (self.heating_c + self.cooling_c);
            let half = 0.5 * min_gap;
            tracing::warn!(
                original_heating_c = self.heating_c,
                original_cooling_c = self.cooling_c,
                gap_c = gap,
                required_gap_c = min_gap,
                new_heating_c = avg - half,
                new_cooling_c = avg + half,
                "setpoints too close or inverted; reconciled to midpoint with {} C separation",
                min_gap,
            );
            Self {
                heating_c: avg - half,
                cooling_c: avg + half,
            }
        } else {
            self
        }
    }

    /// `reconcile_for_deadband`, keeping the axis the config named: a
    /// constant setpoint the config (an override's constant among them)
    /// sets is a named axis and is never moved, so a deadband violation
    /// opens on the unnamed axis alone. With no axis named this is
    /// `reconcile_for_deadband` exactly. With both axes named there is no
    /// axis to open the gap on, so a violation is the error the control
    /// tier's both-named rule raises (`apply_thermal_setpoint_signal`):
    /// named-constant sides never move, and silently re-centering them
    /// would run a pair the config did not set.
    ///
    /// # Errors
    ///
    /// The both-named case whose cooling-heating gap is below the required
    /// deadband: the error names both constants, the gap and the required
    /// band, and the dwelling's init wrapper prefixes the equipment.
    pub fn reconcile_for_deadband_keeping_named(
        self,
        min_gap: f64,
        heating_named: bool,
        cooling_named: bool,
    ) -> crate::Result<Self> {
        let gap = self.cooling_c - self.heating_c;
        if gap >= min_gap {
            return Ok(self);
        }
        match (heating_named, cooling_named) {
            (true, true) => Err(HaresError::Equipment(format!(
                "the heating setpoint {} °C and the cooling setpoint {} °C are both named \
                 constants and their gap {gap} °C is below the required deadband \
                 {min_gap} °C: named constants are never moved, so the pair cannot be \
                 reconciled; widen the gap between them or leave one side unnamed",
                self.heating_c, self.cooling_c
            ))),
            (true, false) => {
                tracing::warn!(
                    heating_setpoint_c = self.heating_c,
                    original_cooling_c = self.cooling_c,
                    new_cooling_c = self.heating_c + min_gap,
                    "setpoints too close or inverted; the cooling setpoint moved to keep \
                     the named heating setpoint with {min_gap} C separation"
                );
                Ok(Self {
                    heating_c: self.heating_c,
                    cooling_c: self.heating_c + min_gap,
                })
            }
            (false, true) => {
                tracing::warn!(
                    original_heating_c = self.heating_c,
                    cooling_setpoint_c = self.cooling_c,
                    new_heating_c = self.cooling_c - min_gap,
                    "setpoints too close or inverted; the heating setpoint moved to keep \
                     the named cooling setpoint with {min_gap} C separation"
                );
                Ok(Self {
                    heating_c: self.cooling_c - min_gap,
                    cooling_c: self.cooling_c,
                })
            }
            (false, false) => Ok(self.reconcile_for_deadband(min_gap)),
        }
    }

    pub fn with_schedule_override(self, schedule: Option<ScheduleSetpoints>) -> Self {
        let Some(schedule) = schedule else {
            return self;
        };
        let mut merged = self;
        if schedule.no_space_heating {
            merged.heating_c = HEATING_DISABLED_SETPOINT_C;
        } else if let Some(value) = schedule.heating_c {
            merged.heating_c = value;
        }
        if schedule.no_space_cooling {
            merged.cooling_c = COOLING_DISABLED_SETPOINT_C;
        } else if let Some(value) = schedule.cooling_c {
            merged.cooling_c = value;
        }
        merged
    }

    pub fn with_control_override(self, control: Option<RuntimeSetpointOverride>) -> Self {
        let Some(control) = control else {
            return self;
        };
        Self {
            heating_c: control.heating_c.unwrap_or(self.heating_c),
            cooling_c: control.cooling_c.unwrap_or(self.cooling_c),
        }
    }
}

/// Time-varying schedule setpoints and ResStock no-space-conditioning sentinels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScheduleSetpoints {
    pub heating_c: Option<f64>,
    pub cooling_c: Option<f64>,
    pub no_space_heating: bool,
    pub no_space_cooling: bool,
}

/// Runtime control-signal override values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeSetpointOverride {
    pub heating_c: Option<f64>,
    pub cooling_c: Option<f64>,
    /// The explicit event band [°C] a `ThermalSetpoint` signal installed, if
    /// any. `None` means no explicit event band is active, so the thermostat's
    /// active hysteresis follows the configured band.
    pub deadband_c: Option<f64>,
}

/// A unit's setpoint tiers, read without touching the step path: the
/// scheduled tier (static with the schedule override), the runtime tier (an
/// active control-signal override or demand-response offset), and the
/// effective pair the thermostat holds. Stack-only and `Copy`, so a reader
/// may carry it out of a hot loop without allocating.
///
/// An unserved axis reports `None` in every tier. A disabled axis keeps its
/// disabled sentinel in the scheduled and runtime tiers, so a disabled row
/// stays distinct from a missing one; [`Self::effective_heating_c`] and
/// [`Self::effective_cooling_c`] map those sentinels to `None`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThermostatSetpointState {
    /// The static setpoint with the schedule override applied, before any
    /// runtime or demand-response adjustment, or `None` on an unserved axis.
    pub scheduled_heating_c: Option<f64>,
    /// The cooling twin of [`Self::scheduled_heating_c`].
    pub scheduled_cooling_c: Option<f64>,
    /// The runtime override in force (a control signal or a demand-response
    /// offset), or `None` when no adjustment is active. A valid `0.0 C`
    /// override is `Some(0.0)`, distinct from the inactive `None`.
    pub runtime_heating_c: Option<f64>,
    /// The cooling twin of [`Self::runtime_heating_c`].
    pub runtime_cooling_c: Option<f64>,
}

impl ThermostatSetpointState {
    /// The heating setpoint the thermostat actually holds: the runtime tier
    /// over the scheduled one, with the heating disabled sentinel mapped to
    /// `None`. A disabled runtime value never falls back to the schedule.
    #[must_use]
    pub fn effective_heating_c(self) -> Option<f64> {
        Self::effective(
            self.runtime_heating_c,
            self.scheduled_heating_c,
            HEATING_DISABLED_SETPOINT_C,
        )
    }

    /// The cooling twin of [`Self::effective_heating_c`].
    #[must_use]
    pub fn effective_cooling_c(self) -> Option<f64> {
        Self::effective(
            self.runtime_cooling_c,
            self.scheduled_cooling_c,
            COOLING_DISABLED_SETPOINT_C,
        )
    }

    fn effective(runtime_c: Option<f64>, scheduled_c: Option<f64>, disabled_c: f64) -> Option<f64> {
        let value = runtime_c.or(scheduled_c)?;
        (value != disabled_c).then_some(value)
    }
}

/// An active demand-response setpoint adjustment and the tier it composes
/// onto, mirroring the owning unit's dispatch rule. Constructed by the unit
/// that owns the DR state; [`ThermostatFsm::setpoint_state`] applies it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DrSetpoint {
    /// No demand-response offset is active.
    Inactive,
    /// The offset composes onto the scheduled tier: the simple heating
    /// units' rule (`helpers::update_heating_control`), where an active DR
    /// event replaces any control-signal override for the step.
    OnScheduledTier { axis: ThermostatAxis, offset_c: f64 },
    /// The offset composes onto the current effective tier: the cooling
    /// core's and heat-pump heater's rule, where the offset is added to the
    /// setpoint the thermostat would otherwise hold.
    OnEffectiveTier { axis: ThermostatAxis, offset_c: f64 },
}

impl DrSetpoint {
    /// A demand-response offset that composes onto the scheduled tier; a
    /// zero offset is [`Self::Inactive`].
    pub(crate) fn on_scheduled_tier(axis: ThermostatAxis, offset_c: f64) -> Self {
        if offset_c == 0.0 {
            Self::Inactive
        } else {
            Self::OnScheduledTier { axis, offset_c }
        }
    }

    /// A demand-response offset that composes onto the current effective
    /// tier; a zero offset is [`Self::Inactive`].
    pub(crate) fn on_effective_tier(axis: ThermostatAxis, offset_c: f64) -> Self {
        if offset_c == 0.0 {
            Self::Inactive
        } else {
            Self::OnEffectiveTier { axis, offset_c }
        }
    }
}

pub(super) fn lookup_zone_temp(env: &EnvironmentState, zone: ZoneId) -> crate::Result<f64> {
    env.zones
        .iter()
        .find(|z| z.id == zone)
        .map(|z| z.temperature_c)
        .ok_or_else(|| HaresError::Equipment(format!("zone {zone:?} not found")))
}

pub(super) fn is_cycle_change_allowed(
    thermostat: &ThermostatConfig,
    last_mode_switch_at: Option<DateTime<FixedOffset>>,
    now: DateTime<FixedOffset>,
) -> bool {
    if thermostat.min_cycle_time_s <= 0.0 {
        return true;
    }
    let Some(last_switch) = last_mode_switch_at else {
        return true;
    };
    let elapsed_ms = (now - last_switch).num_milliseconds();
    if elapsed_ms <= 0 {
        return true;
    }
    elapsed_ms as f64 / 1000.0 >= thermostat.min_cycle_time_s
}

/// The pure result of [`ThermostatFsm::evaluate_mode_at`].
struct ModeEvaluation {
    /// The mode a commit would land on after the cycle and on/off gates.
    next_mode: ThermostatMode,
    /// The hysteresis candidate before the on/off gate, for the debug log.
    proposed_mode: ThermostatMode,
    /// True when the collapsed-band branch was taken.
    deadband_collision: bool,
    /// True when `min_cycle_time_s` blocked the evaluation.
    cycle_blocked: bool,
    /// True when the minimum on/off time blocked the candidate transition.
    transition_blocked: bool,
    offset: f64,
    hysteresis_c: f64,
    heat_turn_on: f64,
    cool_turn_on: f64,
}

/// Thermostat finite-state machine shared by
/// [`HvacEquipment`](super::HvacEquipment) and
/// [`IdealHvac`](super::ideal_hvac::IdealHvac).
///
/// Both structs embed `pub thermostat_fsm: ThermostatFsm` and delegate to it.
/// Equipment-specific side-effects (e.g. `IdealHvac` clearing
/// `ideal_capacity_w` on Deadband entry) remain in wrapper methods on the
/// owning struct.
#[derive(Clone, Debug, PartialEq)]
pub struct ThermostatFsm {
    pub mode: ThermostatMode,
    pub mode_start_at: Option<DateTime<FixedOffset>>,
    pub last_mode_switch_at: Option<DateTime<FixedOffset>>,
    pub thermostat: ThermostatConfig,
    pub static_setpoints: ThermalSetpoints,
    pub schedule_setpoints: Option<ScheduleSetpoints>,
    pub runtime_setpoints: Option<RuntimeSetpointOverride>,
    pub heating_setpoint_source: Option<ScheduleSource>,
    pub cooling_setpoint_source: Option<ScheduleSource>,
    /// The monotonic instant `schedule_setpoints` was last resolved at.
    ///
    /// Transient preparation state, never checkpointed: `prepare_control`
    /// resolves the pair once per timestep and parks the instant here so the
    /// committing `update_mode_at` at the same step consumes it instead of
    /// reading the sources twice. Keyed on `env.current_time` (the monotonic
    /// fixed-offset instant), never `env.civil_time()`, which repeats an hour
    /// across a fall-back transition.
    profile_setpoints_resolved_at: Option<DateTime<FixedOffset>>,
    /// Minimum time (s) compressor must remain On before an Off transition is
    /// allowed. Prevents short-cycle wear. 0.0 = disabled (default).
    pub min_on_time_s: f64,
    /// Minimum time (s) compressor must remain Off before an On transition is
    /// allowed. Prevents short-cycle wear. 0.0 = disabled (default).
    pub min_off_time_s: f64,
    /// Count of setpoint overrides whose unnamed axis was moved to keep the
    /// required deadband from the named one.
    pub setpoint_violation_count: u64,
    /// Count of runtime steps whose resolved setpoint pair sat below the
    /// required deadband: an override constant against the surviving
    /// schedule tier, or two schedule columns, the collision the init's
    /// static check cannot see. Warn-once per run beside the count; the
    /// dwelling totals the count into the run health.
    pub cross_tier_deadband_events: u64,
    /// Whether the run's first cross-tier deadband collision already
    /// raised its warning.
    cross_tier_warned: bool,
    /// The run's first collision's resolved pair, waiting for the owning
    /// equipment to raise the warning with its name.
    pending_cross_tier_warning: Option<(f64, f64, f64)>,
    /// The configured band, which the release form restores after a named
    /// signal set the band for an event.
    configured_hysteresis_c: f64,
    /// An explicitly configured Ideal HVAC deadband. Init derives it from the
    /// equipment config, and a live band mutation establishes it. IdealHvac
    /// persists whether the rule is active; its value follows the configured band.
    configured_explicit_band_c: Option<f64>,
    /// Count of deadband collisions where `heat_turn_on >= cool_turn_on`
    /// in `update_mode()`. Gated on `observe` for diagnostic CSV output.
    #[cfg(feature = "observe")]
    pub deadband_collision_count: u64,
    /// Whether the run's first deadband collision already raised its
    /// warning: a zero-width band sits in the collision branch every step
    /// by construction, so the warning is once-per-run and the count
    /// carries the per-step record.
    deadband_collision_warned: bool,
}

impl ThermostatFsm {
    /// Rewinds the thermostat's schedule setpoint sources to their seeds
    /// and cursors: the warm-up boundary's call, so production reads them
    /// from the construction position, whatever the warm-up drew.
    pub fn reset_schedule_sources(&mut self) {
        self.profile_setpoints_resolved_at = None;
        if let Some(source) = self.heating_setpoint_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.cooling_setpoint_source.as_mut() {
            source.reset();
        }
    }

    /// Schedule column indices referenced by the thermostat's setpoint
    /// sources, heating then cooling. The live roster retains these named
    /// slots while the equipment is detached from a dwelling.
    #[must_use]
    pub fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            self.heating_setpoint_source.as_ref(),
            self.cooling_setpoint_source.as_ref(),
        ])
    }

    /// Rewrites thermostat setpoint column references after retained schedule
    /// data rejoins at different indices. Returns `false` without mutating
    /// when any requested old index is absent.
    pub fn remap_schedule_columns(&mut self, remaps: &[ScheduleColumnRemap]) -> bool {
        let mut sources = [
            self.heating_setpoint_source.as_mut(),
            self.cooling_setpoint_source.as_mut(),
        ];
        crate::schedule_helpers::remap_schedule_sources(&mut sources, remaps)
    }

    /// The thermostat's turn-on/turn-off threshold temperatures per axis,
    /// the thresholds `update_mode_at` switches on (thermostat.rs:432-435).
    /// Returns `((heat_turn_on, heat_turn_off), (cool_turn_on, cool_turn_off))`.
    pub fn band_edges(&self) -> ((f64, f64), (f64, f64)) {
        let setpoints = self.effective_setpoints();
        let hysteresis = self.thermostat.hysteresis_c;
        // `deadband_offset` is validated at thermostat construction
        // (`ThermostatConfig::validate`), so no clamp is needed here.
        let offset = self.thermostat.deadband_offset;
        (
            (
                setpoints.heating_c - hysteresis * (1.0 - offset),
                setpoints.heating_c + hysteresis * offset,
            ),
            (
                setpoints.cooling_c + hysteresis * (1.0 - offset),
                setpoints.cooling_c - hysteresis * offset,
            ),
        )
    }

    /// The band a cycling unit's duty fraction modulates over, per axis:
    /// `(zero_delivery_edge, full_delivery_edge)`.
    ///
    /// The zero-delivery edge is the axis setpoint, the same target the
    /// ideal path's solve holds the zone to, not the FSM's release edge:
    /// the release edge is the latch boundary, and anchoring the fraction
    /// there biases the controller's settling point a `deadband_offset`
    /// past the setpoint, toward over-delivery. The full-delivery edge
    /// stays the call edge. `cycling_load_fraction` applies the minimum
    /// span floor itself.
    pub fn duty_bands(&self) -> ((f64, f64), (f64, f64)) {
        let setpoints = self.effective_setpoints();
        let ((heat_on, _), (cool_on, _)) = self.band_edges();
        (
            (setpoints.heating_c, heat_on),
            (setpoints.cooling_c, cool_on),
        )
    }

    pub fn new(static_setpoints: ThermalSetpoints) -> Self {
        let thermostat = ThermostatConfig::default();
        Self {
            mode: ThermostatMode::Deadband,
            mode_start_at: None,
            last_mode_switch_at: None,
            configured_hysteresis_c: thermostat.hysteresis_c,
            configured_explicit_band_c: None,
            thermostat,
            static_setpoints,
            schedule_setpoints: None,
            runtime_setpoints: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            profile_setpoints_resolved_at: None,
            min_on_time_s: 0.0,
            min_off_time_s: 0.0,
            setpoint_violation_count: 0,
            cross_tier_deadband_events: 0,
            cross_tier_warned: false,
            pending_cross_tier_warning: None,
            #[cfg(feature = "observe")]
            deadband_collision_count: 0,
            deadband_collision_warned: false,
        }
    }

    /// Validates the configured thermostat and records its band as the one
    /// the release form restores. Owners call it at init, after setting
    /// `thermostat` from their configuration and after their setpoints
    /// have landed on the FSM.
    pub fn validate_configuration(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        self.thermostat.validate(env)?;
        self.configured_hysteresis_c = self.thermostat.hysteresis_c;
        self.validate_setpoint_band()?;
        Ok(())
    }

    /// Records whether the full configured Ideal band governs setpoint gaps.
    /// Init derives this from the equipment config; checkpoint restore uses the
    /// persisted provenance because a live mutation can also establish it.
    pub(crate) fn set_configured_explicit_band_c(&mut self, band_c: Option<f64>) {
        self.configured_explicit_band_c = band_c;
    }

    /// The configured band [°C] the thermostat restores when no explicit event
    /// band is active.
    #[must_use]
    pub fn configured_hysteresis_c(&self) -> f64 {
        self.configured_hysteresis_c
    }

    /// Whether the Ideal setpoint rule uses the full configured band rather
    /// than the analytical hysteresis minimum.
    #[must_use]
    pub fn has_explicit_configured_band(&self) -> bool {
        self.configured_explicit_band_c.is_some()
    }

    /// Applies a live configured-band change without displacing an explicit
    /// event band.
    ///
    /// A value equal to the current configured band is a no-op and preserves
    /// an Ideal unit's implicit analytical setpoint-gap provenance. An actual
    /// configured-band transition updates the configured band (and establishes
    /// explicit-band provenance on Ideal units), and updates active hysteresis
    /// immediately only when the runtime setpoint override carries no explicit
    /// event band; an event band survives until the release form restores the
    /// newly configured band.
    pub fn apply_configured_hysteresis_c(&mut self, new_hyst: f64) {
        if new_hyst == self.configured_hysteresis_c {
            return;
        }
        self.configured_hysteresis_c = new_hyst;
        if self.thermostat.band_class == ThermostatBandClass::Ideal
            || self.configured_explicit_band_c.is_some()
        {
            self.configured_explicit_band_c = Some(new_hyst);
        }
        if self.runtime_setpoints.and_then(|r| r.deadband_c).is_none() {
            self.thermostat.hysteresis_c = new_hyst;
        }
    }

    /// Validates a candidate configured band before it is applied.
    ///
    /// The candidate must lie in the thermostat class's band range and leave
    /// the current scheduled setpoint pair separated by at least the gap the
    /// candidate band requires: the analytical minimum
    /// ([`ThermostatConfig::min_setpoint_gap_c`]), or the full band when an
    /// Ideal unit has an explicitly configured deadband. Nothing is mutated
    /// and no setpoint moves, so a rejected candidate leaves every state field
    /// untouched.
    ///
    /// # Errors
    ///
    /// [`HaresError::ThermostatBand`] when the candidate is outside the
    /// thermostat class's range, and [`HaresError::Control`] when the current
    /// scheduled heating/cooling pair sits below the required separation.
    pub fn validate_configured_hysteresis_candidate(
        &self,
        candidate_hyst: f64,
    ) -> crate::Result<()> {
        self.validate_configured_hysteresis_candidate_with_provenance(candidate_hyst, false)
    }

    /// Validates a live Ideal band update as an explicit configured band even
    /// when the equipment config originally left the band unspecified.
    ///
    /// # Errors
    ///
    /// The same band-range and current-setpoint-gap errors as
    /// [`Self::validate_configured_hysteresis_candidate`].
    pub fn validate_explicit_configured_hysteresis_candidate(
        &self,
        candidate_hyst: f64,
    ) -> crate::Result<()> {
        self.validate_configured_hysteresis_candidate_with_provenance(candidate_hyst, true)
    }

    fn validate_configured_hysteresis_candidate_with_provenance(
        &self,
        candidate_hyst: f64,
        live_ideal_band_is_explicit: bool,
    ) -> crate::Result<()> {
        validate_thermostat_band_c(
            self.thermostat.band_class,
            self.thermostat.band_field(),
            candidate_hyst,
        )?;
        let candidate_config = ThermostatConfig {
            hysteresis_c: candidate_hyst,
            ..self.thermostat
        };
        let required_gap_c =
            if live_ideal_band_is_explicit || self.configured_explicit_band_c.is_some() {
                candidate_hyst
            } else {
                candidate_config.min_setpoint_gap_c()
            };
        let setpoints = self
            .static_setpoints
            .with_schedule_override(self.schedule_setpoints);
        let gap_c = setpoints.cooling_c - setpoints.heating_c;
        if gap_c < required_gap_c {
            return Err(HaresError::Control(format!(
                "configured hysteresis {candidate_hyst} °C requires a cooling-heating gap \
                 of at least {required_gap_c} °C, but the current setpoints are {gap_c} °C \
                 apart (heating {}, cooling {})",
                setpoints.heating_c, setpoints.cooling_c
            )));
        }
        Ok(())
    }

    /// The setpoint plausibility band at the thermostat boundary: every
    /// setpoint value the FSM carries must lie inside
    /// [`SETPOINT_PLAUSIBILITY_MIN_C`, `SETPOINT_PLAUSIBILITY_MAX_C`] C,
    /// the same band the schedule resolution enforces on the HPXML
    /// profiles and the schedule columns, or be the side's own disabled
    /// setpoint. The FSM is the one choke point
    /// every setpoint surface lands on (the HPXML resolution's profiles,
    /// the config's `*_setpoint_c` constants, the programmatic builders,
    /// a user-authored typed config's source), and every owner calls
    /// [`ThermostatFsm::validate_configuration`] at init after its
    /// setpoints land and before the first step, so an out-of-band value
    /// driving the HVAC at it. The sweep reads the literal values a
    /// source declares, through
    /// [`ScheduleSource::declared_literal_values`], whose match is
    /// exhaustive where the enum is defined, so a source shape added
    /// there fails to compile until its author states which of its
    /// values the band reads.
    ///
    /// # Errors
    ///
    /// The first value outside the band, named with its side.
    fn validate_setpoint_band(&self) -> crate::Result<()> {
        Self::validate_setpoint_value(
            "heating",
            HEATING_DISABLED_SETPOINT_C,
            self.static_setpoints.heating_c,
        )?;
        Self::validate_setpoint_value(
            "cooling",
            COOLING_DISABLED_SETPOINT_C,
            self.static_setpoints.cooling_c,
        )?;
        for (side, disabled_c, source) in [
            (
                "heating",
                HEATING_DISABLED_SETPOINT_C,
                &self.heating_setpoint_source,
            ),
            (
                "cooling",
                COOLING_DISABLED_SETPOINT_C,
                &self.cooling_setpoint_source,
            ),
        ] {
            let Some(source) = source else {
                continue;
            };
            for value in source.declared_literal_values() {
                Self::validate_setpoint_value(side, disabled_c, value)?;
            }
        }
        Ok(())
    }

    /// One setpoint value's plausibility: outside the band fails, naming
    /// the side, the value and the band, with the unit mistake the band
    /// exists to catch stated. A NaN fails the range check like any
    /// other impossible value. The side's own disabled setpoint is the
    /// exception: it is the off-state the thermostat's own
    /// schedule-override path installs for a disabled side, so a schedule
    /// hour carrying it declares the side off for that hour and is a
    /// declared input, not a misread temperature. The other side's
    /// sentinel is not an off-state here (a heating setpoint of +999 C
    /// drives heating at every hour), so it keeps failing.
    fn validate_setpoint_value(
        side: &str,
        disabled_setpoint_c: f64,
        value: f64,
    ) -> crate::Result<()> {
        if (SETPOINT_PLAUSIBILITY_MIN_C..=SETPOINT_PLAUSIBILITY_MAX_C).contains(&value)
            || value == disabled_setpoint_c
        {
            return Ok(());
        }
        Err(HaresError::Equipment(format!(
            "the {side} setpoint {value} °C is outside the plausible range \
             [{SETPOINT_PLAUSIBILITY_MIN_C}, {SETPOINT_PLAUSIBILITY_MAX_C}] °C; setpoints \
             are Celsius, and a Fahrenheit value in a Celsius field is the usual cause"
        )))
    }

    /// Validates and restores a checkpointed thermostat band state atomically:
    /// the configured band, the optional explicit event band carried by the
    /// runtime setpoint override, and the active hysteresis the checkpoint
    /// recorded. The active hysteresis must equal the event band when one is
    /// present, otherwise the configured band. A release-shaped override with
    /// neither named setpoint cannot carry an event band. An explicitly
    /// configured Ideal setpoint gap follows the restored configured band.
    /// Nothing mutates unless every check passes.
    ///
    /// # Errors
    ///
    /// [`HaresError::ThermostatBand`] when the configured or event band lies
    /// outside the thermostat class's range, and [`HaresError::Equipment`]
    /// when the recorded active hysteresis disagrees with the restored bands
    /// or a release-shaped override carries an event band.
    pub fn restore_band_state(
        &mut self,
        configured_c: f64,
        restored_hysteresis_c: f64,
        runtime_setpoints: Option<RuntimeSetpointOverride>,
    ) -> crate::Result<()> {
        if runtime_setpoints.is_some_and(|runtime| {
            runtime.deadband_c.is_some()
                && runtime.heating_c.is_none()
                && runtime.cooling_c.is_none()
        }) {
            return Err(HaresError::Equipment(
                "a thermostat release override cannot carry an explicit event deadband".to_string(),
            ));
        }
        let event_deadband_c = runtime_setpoints.and_then(|runtime| runtime.deadband_c);
        validate_thermostat_band_c(
            self.thermostat.band_class,
            self.thermostat.band_field(),
            configured_c,
        )?;
        if let Some(event_c) = event_deadband_c {
            validate_thermostat_band_c(self.thermostat.band_class, "deadband_c", event_c)?;
        }
        let expected_hysteresis_c = event_deadband_c.unwrap_or(configured_c);
        if restored_hysteresis_c != expected_hysteresis_c {
            return Err(HaresError::Equipment(format!(
                "restored thermostat hysteresis {restored_hysteresis_c} °C does not match \
                 the {expected_hysteresis_c} °C held by the restored configured and event bands"
            )));
        }
        self.configured_hysteresis_c = configured_c;
        if self.configured_explicit_band_c.is_some() {
            self.configured_explicit_band_c = Some(configured_c);
        }
        self.thermostat.hysteresis_c = restored_hysteresis_c;
        Ok(())
    }

    /// Rejects a preserved effective setpoint pair whose gap is below the
    /// replacement's required separation.
    fn require_effective_gap(candidate: &ThermostatFsm, required_gap_c: f64) -> crate::Result<()> {
        let effective = candidate.effective_setpoints();
        let gap_c = effective.cooling_c - effective.heating_c;
        if gap_c < required_gap_c {
            return Err(HaresError::Control(format!(
                "preserved setpoints heating {} C and cooling {} C have a {gap_c} C gap below \
                 the replacement's required {required_gap_c} C {band_class:?} thermostat separation",
                effective.heating_c,
                effective.cooling_c,
                band_class = candidate.thermostat.band_class,
            )));
        }
        Ok(())
    }

    /// Validates and installs a preserved thermostat setpoint/schedule
    /// snapshot on an initialized replacement, then resets the elapsed
    /// thermostat timers and mode to the freshly initialized state.
    ///
    /// Only the axes both donor and replacement serve transfer; an axis the
    /// donor does not serve keeps the replacement's configured state. The
    /// replacement's configured thermostat band (`configured_hysteresis_c`),
    /// configured band provenance, and `min_on_time_s` / `min_off_time_s` are
    /// never replaced. A transferred runtime event band and the effective
    /// setpoint pair are validated against the replacement's
    /// [`ThermostatBandClass`] and required setpoint gap before any state
    /// commits; a single-axis replacement reconciles its unserved static
    /// partner axis to that gap, while a dual-axis replacement fails closed.
    /// A rejection leaves the FSM unchanged.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] for an out-of-band setpoint or unpaired
    /// event deadband, [`HaresError::ThermostatBand`] for a band outside the
    /// replacement class, and [`HaresError::Control`] when the effective
    /// cooling-heating gap is below the replacement's required separation.
    pub(crate) fn apply_preserved_continuity(
        &mut self,
        state: &super::continuity::HvacContinuityState,
        replacement_axes: ThermostatAxes,
    ) -> crate::Result<()> {
        let mut candidate = self.clone();
        let configured_band = self.configured_hysteresis_c;
        let replacement_required_gap_c = self.configured_explicit_band_c.unwrap_or_else(|| {
            ThermostatConfig {
                hysteresis_c: configured_band,
                ..self.thermostat
            }
            .min_setpoint_gap_c()
        });

        let (transfer_heating, transfer_cooling) = state.transferred_axes(replacement_axes);
        if transfer_heating {
            candidate.static_setpoints.heating_c = state.static_setpoints.heating_c;
        }
        if transfer_cooling {
            candidate.static_setpoints.cooling_c = state.static_setpoints.cooling_c;
        }

        if let Some(schedule) = state.schedule_setpoints {
            if transfer_heating && let Some(value) = schedule.heating_c {
                Self::validate_setpoint_value("heating", HEATING_DISABLED_SETPOINT_C, value)?;
            }
            if transfer_cooling && let Some(value) = schedule.cooling_c {
                Self::validate_setpoint_value("cooling", COOLING_DISABLED_SETPOINT_C, value)?;
            }
        }
        let candidate_schedule = candidate.schedule_setpoints.unwrap_or_default();
        let donor_schedule = state.schedule_setpoints.unwrap_or_default();
        let merged_schedule = ScheduleSetpoints {
            heating_c: if transfer_heating {
                donor_schedule.heating_c
            } else {
                candidate_schedule.heating_c
            },
            cooling_c: if transfer_cooling {
                donor_schedule.cooling_c
            } else {
                candidate_schedule.cooling_c
            },
            no_space_heating: if transfer_heating {
                donor_schedule.no_space_heating
            } else {
                candidate_schedule.no_space_heating
            },
            no_space_cooling: if transfer_cooling {
                donor_schedule.no_space_cooling
            } else {
                candidate_schedule.no_space_cooling
            },
        };
        candidate.schedule_setpoints =
            (merged_schedule != ScheduleSetpoints::default()).then_some(merged_schedule);

        if let Some(runtime) = state.runtime_setpoints {
            if runtime.deadband_c.is_some()
                && runtime.heating_c.is_none()
                && runtime.cooling_c.is_none()
            {
                return Err(HaresError::Equipment(
                    "continuity runtime_setpoints carries an event deadband without a named \
                     setpoint"
                        .to_string(),
                ));
            }
            if transfer_heating && let Some(value) = runtime.heating_c {
                Self::validate_setpoint_value("heating", HEATING_DISABLED_SETPOINT_C, value)?;
            }
            if transfer_cooling && let Some(value) = runtime.cooling_c {
                Self::validate_setpoint_value("cooling", COOLING_DISABLED_SETPOINT_C, value)?;
            }
        }
        let candidate_runtime = candidate.runtime_setpoints.unwrap_or_default();
        let donor_runtime = state.runtime_setpoints.unwrap_or_default();
        let mut merged_runtime = RuntimeSetpointOverride {
            heating_c: if transfer_heating {
                donor_runtime.heating_c
            } else {
                candidate_runtime.heating_c
            },
            cooling_c: if transfer_cooling {
                donor_runtime.cooling_c
            } else {
                candidate_runtime.cooling_c
            },
            deadband_c: None,
        };
        let donor_transferred_active = (transfer_heating && donor_runtime.heating_c.is_some())
            || (transfer_cooling && donor_runtime.cooling_c.is_some());
        let runtime_active =
            merged_runtime.heating_c.is_some() || merged_runtime.cooling_c.is_some();
        merged_runtime.deadband_c = if !runtime_active {
            None
        } else if donor_transferred_active {
            donor_runtime.deadband_c
        } else {
            candidate_runtime.deadband_c
        };
        let event_band_c = merged_runtime.deadband_c;
        candidate.runtime_setpoints = runtime_active.then_some(merged_runtime);

        if let Some(band_c) = event_band_c {
            validate_thermostat_band_c(candidate.thermostat.band_class, "deadband_c", band_c)?;
        }
        candidate.thermostat.hysteresis_c = event_band_c.unwrap_or(configured_band);
        candidate.validate_setpoint_band()?;

        let required_gap_c = event_band_c.unwrap_or(replacement_required_gap_c);
        match replacement_axes {
            ThermostatAxes::Both => Self::require_effective_gap(&candidate, required_gap_c)?,
            ThermostatAxes::One(_) => {
                candidate.static_setpoints = candidate
                    .static_setpoints
                    .reconcile_for_deadband_keeping_named(
                        required_gap_c,
                        replacement_axes.serves(ThermostatAxis::Heating),
                        replacement_axes.serves(ThermostatAxis::Cooling),
                    )?;
                let effective = candidate.effective_setpoints();
                if effective.cooling_c - effective.heating_c < required_gap_c {
                    let reconciled = effective.reconcile_for_deadband_keeping_named(
                        required_gap_c,
                        replacement_axes.serves(ThermostatAxis::Heating),
                        replacement_axes.serves(ThermostatAxis::Cooling),
                    )?;
                    match replacement_axes {
                        ThermostatAxes::One(ThermostatAxis::Heating) => {
                            candidate.static_setpoints.cooling_c = reconciled.cooling_c;
                        }
                        ThermostatAxes::One(ThermostatAxis::Cooling) => {
                            candidate.static_setpoints.heating_c = reconciled.heating_c;
                        }
                        ThermostatAxes::Both => unreachable!("handled by the other match arm"),
                    }
                }
                candidate.validate_setpoint_band()?;
                Self::require_effective_gap(&candidate, required_gap_c)?;
            }
        }

        candidate.mode = ThermostatMode::Deadband;
        candidate.mode_start_at = None;
        candidate.last_mode_switch_at = None;
        candidate.profile_setpoints_resolved_at = None;
        candidate.setpoint_violation_count = 0;
        candidate.cross_tier_deadband_events = 0;
        candidate.cross_tier_warned = false;
        candidate.pending_cross_tier_warning = None;
        #[cfg(feature = "observe")]
        {
            candidate.deadband_collision_count = 0;
        }
        candidate.deadband_collision_warned = false;
        *self = candidate;
        Ok(())
    }

    pub fn effective_setpoints(&self) -> ThermalSetpoints {
        self.static_setpoints
            .with_schedule_override(self.schedule_setpoints)
            .with_control_override(self.runtime_setpoints)
    }

    /// The setpoint tiers this thermostat resolves for a unit serving
    /// `axes`, with `dr` naming any active demand-response adjustment. The
    /// pure read behind [`crate::Equipment::thermostat_setpoint_state`].
    pub(crate) fn setpoint_state(
        &self,
        axes: ThermostatAxes,
        dr: DrSetpoint,
    ) -> ThermostatSetpointState {
        let scheduled = self
            .static_setpoints
            .with_schedule_override(self.schedule_setpoints);
        let explicit = self.runtime_setpoints.unwrap_or_default();
        ThermostatSetpointState {
            scheduled_heating_c: axes
                .serves(ThermostatAxis::Heating)
                .then_some(scheduled.heating_c),
            scheduled_cooling_c: axes
                .serves(ThermostatAxis::Cooling)
                .then_some(scheduled.cooling_c),
            runtime_heating_c: Self::runtime_axis(
                axes.serves(ThermostatAxis::Heating),
                explicit.heating_c,
                scheduled.heating_c,
                HEATING_DISABLED_SETPOINT_C,
                ThermostatAxis::Heating,
                dr,
            ),
            runtime_cooling_c: Self::runtime_axis(
                axes.serves(ThermostatAxis::Cooling),
                explicit.cooling_c,
                scheduled.cooling_c,
                COOLING_DISABLED_SETPOINT_C,
                ThermostatAxis::Cooling,
                dr,
            ),
        }
    }

    /// One axis's runtime tier. An active demand-response offset wins,
    /// composed onto the tier its owning rule names, else the explicit
    /// control-signal override. A disabled base stays disabled: the offset
    /// is never added to the sentinel, so a disabled axis reports its own
    /// sentinel rather than a shifted nonsense value.
    fn runtime_axis(
        served: bool,
        explicit_c: Option<f64>,
        scheduled_c: f64,
        disabled_c: f64,
        axis: ThermostatAxis,
        dr: DrSetpoint,
    ) -> Option<f64> {
        if !served {
            return None;
        }
        let dr_base = match dr {
            DrSetpoint::Inactive => None,
            DrSetpoint::OnScheduledTier {
                axis: dr_axis,
                offset_c,
            } => (dr_axis == axis).then_some((scheduled_c, offset_c)),
            DrSetpoint::OnEffectiveTier {
                axis: dr_axis,
                offset_c,
            } => (dr_axis == axis).then_some((explicit_c.unwrap_or(scheduled_c), offset_c)),
        };
        match dr_base {
            Some((base_c, offset_c)) if base_c != disabled_c => Some(base_c + offset_c),
            Some((base_c, _)) => Some(base_c),
            None => explicit_c,
        }
    }

    /// The runtime cross-tier deadband check: the resolved pair (the
    /// override constants and the surviving schedule tier among them)
    /// sat below the pair's required separation, the collision the init's
    /// static check cannot see because it reads the statics alone. The
    /// required separation is an explicitly configured band when present, else
    /// the analytical minimum separation of the hysteresis in force. Every
    /// violating step counts; the run's first
    /// also parks the pair for the owning equipment to raise as a run
    /// warning naming both tiers.
    fn note_cross_tier_deadband(&mut self, setpoints: &ThermalSetpoints) {
        let required_gap_c = self.required_setpoint_gap_c();
        if setpoints.cooling_c - setpoints.heating_c >= required_gap_c {
            return;
        }
        self.cross_tier_deadband_events = self.cross_tier_deadband_events.saturating_add(1);
        if !self.cross_tier_warned {
            self.cross_tier_warned = true;
            self.pending_cross_tier_warning =
                Some((setpoints.heating_c, setpoints.cooling_c, required_gap_c));
        }
    }

    /// The separation the resolved setpoint pair must keep. An explicitly
    /// configured band wins; otherwise the analytical minimum separation of
    /// the hysteresis currently in force. A signal that named its own deadband
    /// validates that pair against the band it carried directly, so the band
    /// does not need to persist here for later signals.
    fn required_setpoint_gap_c(&self) -> f64 {
        self.configured_explicit_band_c
            .unwrap_or_else(|| self.thermostat.min_setpoint_gap_c())
    }

    /// Takes the run's first cross-tier collision's resolved pair, if it
    /// has not been taken: the owning equipment turns it into the run
    /// warning with its own name.
    pub fn take_cross_tier_warning(&mut self) -> Option<(f64, f64, f64)> {
        self.pending_cross_tier_warning.take()
    }

    /// Takes and resets the cross-tier collision count: the per-step
    /// delta the owner's `take_health_counts` hands the dwelling.
    pub fn take_cross_tier_deadband_count(&mut self) -> u64 {
        std::mem::take(&mut self.cross_tier_deadband_events)
    }

    /// Drops the transient schedule-resolution marker without touching the
    /// resolved `schedule_setpoints` themselves.
    ///
    /// Because the marker is keyed by monotonic `env.current_time`, a marker
    /// from step `k` cannot match step `k+1`; owners clear it on early-exit
    /// and restore paths so a direct same-instant retry or restored run does
    /// not reuse a preparation from an abandoned attempt.
    pub fn clear_control_preparation(&mut self) {
        self.profile_setpoints_resolved_at = None;
    }

    /// Resolves `schedule_setpoints` at most once per timestep.
    ///
    /// Idempotent across repeated `prepare_control` calls at the same
    /// `env.current_time`: the second call returns `Ok(())` without reading
    /// the sources again. The marker is set only after the whole pair
    /// resolves, so a partial failure (the heating source succeeds and the
    /// cooling source errors) leaves it unset. Equipment owners park that error
    /// and fail the committing pass closed without re-reading; a direct FSM
    /// commit resolves again rather than treating the partial pair as complete.
    ///
    /// # Errors
    ///
    /// The first failing schedule source's error, unchanged.
    pub fn ensure_profile_setpoints(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        if self.profile_setpoints_resolved_at == Some(env.current_time) {
            return Ok(());
        }
        self.resolve_profile_setpoints(env)?;
        self.profile_setpoints_resolved_at = Some(env.current_time);
        Ok(())
    }

    /// Consumes a matching preparation marker or resolves `schedule_setpoints`
    /// now.
    ///
    /// When [`Self::ensure_profile_setpoints`] already resolved the schedule
    /// pair at this `env.current_time`, the marker is cleared and the prepared
    /// setpoints are reused without advancing stateful schedule sources again.
    /// Otherwise any stale marker is cleared and the sources are read now.
    pub(crate) fn consume_or_resolve_profile_setpoints(
        &mut self,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let already_resolved = self.profile_setpoints_resolved_at.take() == Some(env.current_time);
        if !already_resolved {
            self.resolve_profile_setpoints(env)?;
        }
        Ok(())
    }

    /// Resolve the current setpoint from config-owned schedule data and inject
    /// as `schedule_setpoints`. Priority:
    ///   1. Per-timestep schedule array (from CSV column)
    ///   2. 24-hour weekday/weekend profile (from HPXML thermostat)
    ///   3. None -- falls through to static_setpoints
    ///
    /// A source whose read fails is an error: a configured schedule the
    /// step cannot read is corrupt input, not the absence of a schedule.
    pub fn resolve_profile_setpoints(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        if self.heating_setpoint_source.is_none() && self.cooling_setpoint_source.is_none() {
            return Ok(());
        }

        let heating_c = match self.heating_setpoint_source.as_mut() {
            Some(source) => Some(source.value_at(env)?),
            None => None,
        };
        let cooling_c = match self.cooling_setpoint_source.as_mut() {
            Some(source) => Some(source.value_at(env)?),
            None => None,
        };

        if heating_c.is_some() || cooling_c.is_some() {
            self.schedule_setpoints = Some(ScheduleSetpoints {
                heating_c,
                cooling_c,
                ..ScheduleSetpoints::default()
            });
        } else {
            self.schedule_setpoints = None;
        }
        Ok(())
    }

    /// Set the thermostat mode and record the transition timestamp.
    ///
    /// This is the only correct way to change `mode`. It atomically updates
    /// `mode_start_at` to `when`, upholding the invariant that `mode_start_at`
    /// always reflects when the current mode began. Callers that bypass this
    /// method by assigning `mode` directly will silently break minimum on/off
    /// time enforcement in `can_transition_mode`.
    pub fn set_mode(&mut self, mode: ThermostatMode, when: DateTime<FixedOffset>) {
        if self.mode != mode {
            self.mode = mode;
            self.last_mode_switch_at = Some(when);
            self.mode_start_at = Some(when);
        }
    }

    /// Returns `false` when a minimum on-time or off-time constraint blocks the
    /// proposed mode transition.
    ///
    /// - Deadband → any On mode: blocked until the unit has been Off for at least
    ///   `min_off_time_s` (compressor short-cycle protection on restart).
    /// - Any On mode → Deadband: blocked until the unit has been On for at least
    ///   `min_on_time_s` (compressor short-cycle protection on shutdown).
    /// - On mode → different On mode (e.g. Heating↔Cooling reversal): blocked
    ///   until `min_on_time_s` in the current mode has elapsed.
    ///
    /// Returns `true` when `mode_start_at` is `None` (first transition ever) or
    /// when the minimum duration for the current mode has elapsed.
    pub fn can_transition_mode(
        &self,
        proposed: ThermostatMode,
        now: DateTime<FixedOffset>,
    ) -> bool {
        if self.mode == proposed {
            return true;
        }
        let Some(start) = self.mode_start_at else {
            return true;
        };
        let elapsed_s = (now - start).num_milliseconds().max(0) as f64 / 1000.0;
        let current_is_on = self.mode != ThermostatMode::Deadband;
        let min_s = if current_is_on {
            self.min_on_time_s
        } else {
            self.min_off_time_s
        };
        elapsed_s >= min_s
    }

    /// Core thermostat hysteresis + cycle-time logic. Returns the resolved mode.
    ///
    /// Callers that need to track the target temperature (e.g. `IdealHvac`
    /// maintaining `current_target_c`) should wrap this method and add their
    /// own pre/post hooks rather than modifying the FSM's internals.
    pub fn update_mode(
        &mut self,
        env: &EnvironmentState,
        zone_id: ZoneId,
    ) -> crate::Result<ThermostatMode> {
        let zone_temp = match lookup_zone_temp(env, zone_id) {
            Ok(zone_temp) => zone_temp,
            Err(err) => {
                // The failed commit must not leave preparation for a direct
                // retry at the same instant to mistake for a fresh resolution.
                self.clear_control_preparation();
                return Err(err);
            }
        };
        self.update_mode_at(env, zone_temp)
    }

    /// [`Self::update_mode`] at a zone temperature the caller already read.
    ///
    /// Consumes the preparation marker unconditionally on entry: when
    /// [`Self::ensure_profile_setpoints`] already resolved the schedule pair at
    /// this `env.current_time` the resolved setpoints are reused, otherwise the
    /// sources are read here. Consuming rather than leaving the marker sticky
    /// keeps a direct caller that invokes this method twice at a constant
    /// timestamp advancing `Shared` / `Stochastic` sources exactly as it did
    /// before the preparation split.
    ///
    /// A setpoint source whose read fails is an error; the caller names the
    /// equipment that owns the source.
    pub fn update_mode_at(
        &mut self,
        env: &EnvironmentState,
        zone_temp: f64,
    ) -> crate::Result<ThermostatMode> {
        self.consume_or_resolve_profile_setpoints(env)?;
        self.update_mode_at_current_schedule(env, zone_temp)
    }

    /// Evaluates the thermostat against the schedule tier already resolved
    /// for this step. Callers resolving sources themselves use this to avoid
    /// advancing a stateful source twice.
    pub(crate) fn update_mode_at_current_schedule(
        &mut self,
        env: &EnvironmentState,
        zone_temp: f64,
    ) -> crate::Result<ThermostatMode> {
        let setpoints = self.effective_setpoints();
        self.note_cross_tier_deadband(&setpoints);

        tracing::debug!(
            zone_temp,
            heating_setpoint = setpoints.heating_c,
            cooling_setpoint = setpoints.cooling_c,
            current_mode = ?self.mode,
            "update_mode: evaluating mode transition"
        );

        let eval = self.evaluate_mode_at(env.current_time, zone_temp, &setpoints);

        if eval.cycle_blocked {
            tracing::debug!(
                elapsed_s = self
                    .last_mode_switch_at
                    .map(|t| (env.current_time - t).num_milliseconds().max(0) as f64 / 1000.0)
                    .unwrap_or(0.0),
                min_cycle_time_s = self.thermostat.min_cycle_time_s,
                "is_cycle_change_allowed: blocked by min_cycle_time"
            );
            return Ok(self.mode);
        }

        if eval.deadband_collision {
            #[cfg(feature = "observe")]
            {
                self.deadband_collision_count = self.deadband_collision_count.saturating_add(1);
            }
            // Warn once per run: a zero-width band (the ASHRAE 140 cases'
            // declared "20,20" clamp) sits in this branch every step by
            // construction, the ideal delivery resolves the shared bound by
            // the solve's sign, and a per-step warn would flood the run log.
            if !self.deadband_collision_warned {
                self.deadband_collision_warned = true;
                tracing::warn!(
                    heat_turn_on = eval.heat_turn_on,
                    cool_turn_on = eval.cool_turn_on,
                    zone_temp,
                    "deadband collision: heat_turn_on >= cool_turn_on; returning Deadband as safe default"
                );
            }
        }

        tracing::debug!(
            current_mode = ?self.mode,
            next_mode = ?eval.proposed_mode,
            offset = eval.offset,
            hysteresis_c = eval.hysteresis_c,
            "update_mode: computed next_mode"
        );

        if eval.transition_blocked {
            tracing::debug!(
                current_mode = ?self.mode,
                proposed_mode = ?eval.proposed_mode,
                elapsed_s = self
                    .mode_start_at
                    .map(|t| (env.current_time - t).num_milliseconds().max(0) as f64 / 1000.0)
                    .unwrap_or(0.0),
                min_on_time_s = self.min_on_time_s,
                min_off_time_s = self.min_off_time_s,
                "can_transition_mode: blocked by min on/off time"
            );
            return Ok(self.mode);
        }

        self.set_mode(eval.next_mode, env.current_time);
        Ok(self.mode)
    }

    /// The pure hysteresis and gate evaluation behind [`Self::update_mode_at`].
    ///
    /// Reads only `&self` and the caller-resolved setpoints: no state is
    /// committed, no counter advanced, and no warning emitted, so
    /// [`Self::preview_mode_at`] shares the exact decision the committing pass
    /// will take. `next_mode` is the mode the commit would land on after the
    /// minimum-cycle and minimum on/off gates; `proposed_mode` is the
    /// hysteresis candidate before the on/off gate; `deadband_collision`
    /// reports the collapsed-band branch (the caller owns its counter and
    /// warn-once).
    fn evaluate_mode_at(
        &self,
        now: DateTime<FixedOffset>,
        zone_temp: f64,
        setpoints: &ThermalSetpoints,
    ) -> ModeEvaluation {
        let hysteresis_c = self.thermostat.hysteresis_c;
        let offset = self.thermostat.deadband_offset.clamp(0.0, 1.0);
        let cutout = self.thermostat.cutout_ratio;
        let heat_turn_on = setpoints.heating_c - hysteresis_c * (1.0 - offset);
        let cool_turn_on = setpoints.cooling_c + hysteresis_c * (1.0 - offset);

        if !is_cycle_change_allowed(&self.thermostat, self.last_mode_switch_at, now) {
            return ModeEvaluation {
                next_mode: self.mode,
                proposed_mode: self.mode,
                deadband_collision: false,
                cycle_blocked: true,
                transition_blocked: false,
                offset,
                hysteresis_c,
                heat_turn_on,
                cool_turn_on,
            };
        }

        let (proposed_mode, deadband_collision) = if offset > 0.0 {
            match self.mode {
                ThermostatMode::Heating => {
                    if zone_temp > setpoints.heating_c + hysteresis_c * offset {
                        (ThermostatMode::Deadband, false)
                    } else {
                        (ThermostatMode::Heating, false)
                    }
                }
                ThermostatMode::Cooling => {
                    if zone_temp < setpoints.cooling_c - hysteresis_c * offset {
                        (ThermostatMode::Deadband, false)
                    } else {
                        (ThermostatMode::Cooling, false)
                    }
                }
                ThermostatMode::Deadband => {
                    if heat_turn_on >= cool_turn_on {
                        (ThermostatMode::Deadband, true)
                    } else if zone_temp < heat_turn_on {
                        (ThermostatMode::Heating, false)
                    } else if zone_temp > cool_turn_on {
                        (ThermostatMode::Cooling, false)
                    } else {
                        (ThermostatMode::Deadband, false)
                    }
                }
            }
        } else {
            match self.mode {
                ThermostatMode::Heating => {
                    if zone_temp > setpoints.heating_c + hysteresis_c * cutout {
                        (ThermostatMode::Deadband, false)
                    } else {
                        (ThermostatMode::Heating, false)
                    }
                }
                ThermostatMode::Cooling => {
                    if zone_temp < setpoints.cooling_c - hysteresis_c * cutout {
                        (ThermostatMode::Deadband, false)
                    } else {
                        (ThermostatMode::Cooling, false)
                    }
                }
                ThermostatMode::Deadband => {
                    if heat_turn_on >= cool_turn_on {
                        (ThermostatMode::Deadband, true)
                    } else if zone_temp < heat_turn_on {
                        (ThermostatMode::Heating, false)
                    } else if zone_temp > cool_turn_on {
                        (ThermostatMode::Cooling, false)
                    } else {
                        (ThermostatMode::Deadband, false)
                    }
                }
            }
        };

        let transition_blocked = !self.can_transition_mode(proposed_mode, now);
        ModeEvaluation {
            next_mode: if transition_blocked {
                self.mode
            } else {
                proposed_mode
            },
            proposed_mode,
            deadband_collision,
            cycle_blocked: false,
            transition_blocked,
            offset,
            hysteresis_c,
            heat_turn_on,
            cool_turn_on,
        }
    }

    /// The mode [`Self::update_mode_at`] would commit this step, without
    /// committing it.
    ///
    /// Resolves the schedule pair at most once (through
    /// [`Self::ensure_profile_setpoints`]) and evaluates the shared pure
    /// decision. Never mutates `mode`, `mode_start_at`, `last_mode_switch_at`,
    /// the deadband counters, or the parked cross-tier warning, and emits no
    /// warnings: Step 1c uses it to publish the solver's ideal target and the
    /// dynamic end-use route before the committing Step 2a pass.
    ///
    /// # Errors
    ///
    /// The first failing schedule source's error, unchanged.
    pub fn preview_mode_at(
        &mut self,
        env: &EnvironmentState,
        zone_temp: f64,
    ) -> crate::Result<ThermostatMode> {
        self.ensure_profile_setpoints(env)?;
        let setpoints = self.effective_setpoints();
        Ok(self
            .evaluate_mode_at(env.current_time, zone_temp, &setpoints)
            .next_mode)
    }

    /// The mode the committing pass would land on this step from the already
    /// prepared schedule, without resolving sources or committing state.
    ///
    /// Pure `&self`: a caller that ran `prepare_control` for this step reads
    /// the committing pass's exact pre-dispatch decision with zero mutation.
    pub(crate) fn preview_mode_at_prepared(
        &self,
        env: &EnvironmentState,
        zone_temp: f64,
    ) -> ThermostatMode {
        let setpoints = self.effective_setpoints();
        self.evaluate_mode_at(env.current_time, zone_temp, &setpoints)
            .next_mode
    }

    /// The mode the committing pass would land on this step from the already
    /// prepared schedule, composing a demand-response offset onto the
    /// scheduled tier (the simple heating units' rule, matching
    /// [`helpers::update_heating_control`](super::helpers::update_heating_control)).
    ///
    /// Pure `&self`: it reads the prepared setpoints and evaluates the shared
    /// decision without resolving sources or committing state, so a caller
    /// that ran `prepare_control` for this step gets the committing pass's
    /// exact pre-dispatch decision with zero mutation. An `offset_c` of 0.0
    /// composes nothing and reads the prepared tier unchanged.
    pub(crate) fn preview_mode_at_prepared_with_scheduled_dr(
        &self,
        env: &EnvironmentState,
        zone_temp: f64,
        axis: ThermostatAxis,
        offset_c: f64,
    ) -> ThermostatMode {
        let base = self.effective_setpoints();
        let state = self.setpoint_state(
            ThermostatAxes::One(axis),
            DrSetpoint::on_scheduled_tier(axis, offset_c),
        );
        let setpoints = ThermalSetpoints {
            heating_c: if axis == ThermostatAxis::Heating {
                state.runtime_heating_c.unwrap_or(base.heating_c)
            } else {
                base.heating_c
            },
            cooling_c: if axis == ThermostatAxis::Cooling {
                state.runtime_cooling_c.unwrap_or(base.cooling_c)
            } else {
                base.cooling_c
            },
        };
        self.evaluate_mode_at(env.current_time, zone_temp, &setpoints)
            .next_mode
    }

    /// Apply `ThermalSetpoint` and `ThermalSetpointDelta` control signals.
    ///
    /// Returns `Ok(true)` if the signal was handled and `Ok(false)` for an
    /// unrelated signal type. Every check runs before any state changes, so
    /// a rejected signal leaves the thermostat as it was.
    ///
    /// A signal that names no axis (the `ThermalSetpoint` release form, or a
    /// delta carrying neither delta) is stored as is, with no gap check: the
    /// release hands both axes back to the schedule and the band back to its
    /// configured value. Otherwise the effective cooling-heating gap must be
    /// at least the required separation: the signal's `deadband_c` when it
    /// carries one, else an explicitly configured band when present, else the
    /// analytical [`ThermostatConfig::min_setpoint_gap_c`] of the hysteresis in
    /// force.
    /// A named axis is never moved.
    /// When one axis is named, a gap violation moves the other one away from
    /// it, as a thermostat in auto mode pushes the opposite setpoint, and is
    /// logged; when both are named, it is rejected. A `ThermalSetpoint`
    /// deadband, held to the thermostat's class, becomes the hysteresis for
    /// the event, until another named band or the release replaces it.
    pub fn apply_thermal_setpoint_signal(&mut self, signal: &ControlSignal) -> crate::Result<bool> {
        let base = self
            .static_setpoints
            .with_schedule_override(self.schedule_setpoints);
        let prior = self.runtime_setpoints.unwrap_or_default();

        let (mut candidate, band_c, heating_named, cooling_named) = match signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                let band_c = thermal_setpoint_band_c(
                    self.thermostat.band_class,
                    *heating_setpoint_c,
                    *cooling_setpoint_c,
                    *deadband_c,
                )?;
                (
                    RuntimeSetpointOverride {
                        heating_c: *heating_setpoint_c,
                        cooling_c: *cooling_setpoint_c,
                        deadband_c: band_c.or(prior.deadband_c),
                    },
                    band_c,
                    heating_setpoint_c.is_some(),
                    cooling_setpoint_c.is_some(),
                )
            }
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            } => (
                RuntimeSetpointOverride {
                    heating_c: heating_delta_c
                        .map(|d| base.heating_c + d)
                        .or(prior.heating_c),
                    cooling_c: cooling_delta_c
                        .map(|d| base.cooling_c + d)
                        .or(prior.cooling_c),
                    deadband_c: prior.deadband_c,
                },
                None,
                heating_delta_c.is_some(),
                cooling_delta_c.is_some(),
            ),
            _ => return Ok(false),
        };

        if heating_named || cooling_named {
            let required_gap_c = band_c.unwrap_or_else(|| self.required_setpoint_gap_c());
            let effective = base.with_control_override(Some(candidate));
            let gap_c = effective.cooling_c - effective.heating_c;
            if gap_c < required_gap_c {
                match (heating_named, cooling_named) {
                    (true, true) => {
                        return Err(HaresError::Control(format!(
                            "{signal:?} sets heating {} °C and cooling {} °C: the gap {gap_c} °C \
                             is below the required deadband {required_gap_c} °C",
                            effective.heating_c, effective.cooling_c
                        )));
                    }
                    (true, false) => {
                        candidate.cooling_c = Some(effective.heating_c + required_gap_c);
                    }
                    (false, _) => {
                        candidate.heating_c = Some(effective.cooling_c - required_gap_c);
                    }
                }
                self.setpoint_violation_count = self.setpoint_violation_count.saturating_add(1);
                tracing::warn!(
                    heating_c = effective.heating_c,
                    cooling_c = effective.cooling_c,
                    required_gap_c,
                    pushed_heating_c = ?candidate.heating_c,
                    pushed_cooling_c = ?candidate.cooling_c,
                    "setpoint override closer than the required deadband: the unnamed \
                     setpoint was moved away from the named one",
                );
            }
        }

        let is_release = matches!(signal, ControlSignal::ThermalSetpoint { .. })
            && !heating_named
            && !cooling_named;
        if is_release {
            candidate.deadband_c = None;
        }
        if let Some(band_c) = band_c {
            self.thermostat.hysteresis_c = band_c;
        } else if is_release {
            self.thermostat.hysteresis_c = self.configured_hysteresis_c;
        }
        self.runtime_setpoints = Some(candidate);
        Ok(true)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use super::*;
    use hares_types::{GridState, WeatherState, ZoneState};

    fn thermostat_with_cycle_time(min_cycle_time_s: f64) -> ThermostatConfig {
        ThermostatConfig {
            min_cycle_time_s,
            ..ThermostatConfig::default()
        }
    }

    fn utc_time(day: u32, hour: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2018, 1, day, hour, 0, 0)
            .unwrap()
    }

    #[test]
    fn cycle_change_allowed_when_cycle_time_is_zero() {
        let tstat = ThermostatConfig::default(); // min_cycle_time_s = 0.0
        // Should always allow regardless of timing
        assert!(is_cycle_change_allowed(&tstat, None, utc_time(15, 0)));
        assert!(is_cycle_change_allowed(
            &tstat,
            Some(utc_time(15, 0)),
            utc_time(15, 1)
        ));
    }

    /// A schedule hour carrying the engine's disabled setpoint is the
    /// off-state the thermostat's own override path installs (the
    /// `no_space_*` arms), so the band check admits it: Case 650/950's
    /// configuration schedule declares its disabled hours this way. Any
    /// other out-of-band value still fails: the plausibility band's
    /// purpose is the misread-unit catch.
    #[test]
    fn the_disabled_setpoints_admit_their_off_state_through_the_band() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: HEATING_DISABLED_SETPOINT_C,
            cooling_c: 27.0,
        });
        fsm.heating_setpoint_source = Some(ScheduleSource::DailyProfile {
            weekday: [HEATING_DISABLED_SETPOINT_C; 24],
            weekend: [HEATING_DISABLED_SETPOINT_C; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        fsm.cooling_setpoint_source = Some(ScheduleSource::DailyProfile {
            weekday: {
                let mut hours = [COOLING_DISABLED_SETPOINT_C; 24];
                hours[7..18].fill(27.0);
                hours
            },
            weekend: {
                let mut hours = [COOLING_DISABLED_SETPOINT_C; 24];
                hours[7..18].fill(27.0);
                hours
            },
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        fsm.validate_setpoint_band()
            .expect("the off-state hours are declared inputs, not misread temperatures");

        // The other side's sentinel is not this side's off-state: a heating
        // setpoint of +999 C would drive heating at every hour, so the band
        // must keep failing it.
        let cross = ThermostatFsm::new(ThermalSetpoints {
            heating_c: COOLING_DISABLED_SETPOINT_C,
            cooling_c: 27.0,
        });
        let err = cross
            .validate_setpoint_band()
            .expect_err("the cooling sentinel is not a heating off-state");
        assert!(
            err.to_string().contains("heating"),
            "the error names the side: {err}"
        );
    }

    #[test]
    fn a_misread_setpoint_outside_the_band_still_fails() {
        let fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 50.0,
        });
        let err = fsm
            .validate_setpoint_band()
            .expect_err("50 °C is outside the plausible setpoint band");
        assert!(
            err.to_string().contains("cooling"),
            "the error names the side: {err}"
        );
    }

    #[test]
    fn cycle_change_allowed_when_no_previous_switch() {
        let tstat = thermostat_with_cycle_time(60.0);
        assert!(is_cycle_change_allowed(&tstat, None, utc_time(15, 0)));
    }

    #[test]
    fn cycle_change_blocked_within_min_cycle_time() {
        let tstat = thermostat_with_cycle_time(300.0); // 5 minutes
        // Last switch 1 minute ago
        assert!(!is_cycle_change_allowed(
            &tstat,
            Some(utc_time(15, 0)),
            utc_time(15, 0) + chrono::Duration::minutes(1),
        ));
    }

    #[test]
    fn cycle_change_allowed_after_min_cycle_time() {
        let tstat = thermostat_with_cycle_time(300.0);
        // Last switch 6 minutes ago
        assert!(is_cycle_change_allowed(
            &tstat,
            Some(utc_time(15, 0)),
            utc_time(15, 0) + chrono::Duration::minutes(6),
        ));
    }

    #[test]
    fn cycle_change_allowed_after_clock_reset() {
        // Warmup resets clock.current_step = 0, taking current_time back
        // to the start of the day while last_mode_switch_at is a later
        // wall-clock time from the previous warmup iteration.
        let tstat = thermostat_with_cycle_time(60.0);
        // Last switch at 3pm on day 15, now is 12am on day 15 (clock reset)
        assert!(is_cycle_change_allowed(
            &tstat,
            Some(utc_time(15, 15)),
            utc_time(15, 0),
        ));
    }

    #[test]
    fn cycle_change_allowed_exactly_at_boundary() {
        let tstat = thermostat_with_cycle_time(60.0);
        assert!(is_cycle_change_allowed(
            &tstat,
            Some(utc_time(15, 0)),
            utc_time(15, 0) + chrono::Duration::seconds(60),
        ));
    }

    fn fsm_20_24() -> ThermostatFsm {
        ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        })
    }

    fn thermal_setpoint(
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        deadband_c: Option<f64>,
    ) -> hares_types::ControlSignal {
        hares_types::ControlSignal::ThermalSetpoint {
            heating_setpoint_c,
            cooling_setpoint_c,
            deadband_c,
        }
    }

    /// Asserts a rejected signal left the override and the hysteresis as
    /// they were.
    fn assert_rejected_without_state_change(
        fsm: &mut ThermostatFsm,
        signal: &hares_types::ControlSignal,
    ) -> HaresError {
        let before = fsm.clone();
        let err = fsm
            .apply_thermal_setpoint_signal(signal)
            .expect_err("the signal must be rejected");
        assert_eq!(*fsm, before, "a rejected signal must change no state");
        err
    }

    /// The analytical minimum separation preventing simultaneous heating and
    /// cooling eligibility: zero at or below a 0.5 offset (every non-inverted
    /// pair satisfies it), and the exact edge-meeting separation above it.
    #[test]
    fn min_setpoint_gap_c_is_zero_at_or_below_a_half_offset() {
        for offset in [0.0, 0.2, 0.5] {
            let config = ThermostatConfig {
                deadband_offset: offset,
                ..ThermostatConfig::default()
            };
            assert_eq!(config.min_setpoint_gap_c(), 0.0, "offset {offset}");
        }
        for (offset, hysteresis, expected) in [(0.75, 1.0, 0.5), (0.6, 2.0, 0.4), (1.0, 0.5, 0.5)] {
            let config = ThermostatConfig {
                deadband_offset: offset,
                hysteresis_c: hysteresis,
                ..ThermostatConfig::default()
            };
            assert!(
                (config.min_setpoint_gap_c() - expected).abs() < 1e-12,
                "offset {offset}, hysteresis {hysteresis}: {}",
                config.min_setpoint_gap_c()
            );
        }
    }

    /// The OpenStudio-HPXML strict-inversion reconciliation: only a cooling
    /// setpoint below the heating setpoint moves, to the pair's midpoint.
    #[test]
    fn reconcile_inverted_to_midpoint_moves_only_strict_inversions() {
        let inverted = ThermalSetpoints {
            heating_c: 24.0,
            cooling_c: 20.0,
        };
        assert_eq!(
            inverted.reconcile_inverted_to_midpoint(),
            Some(ThermalSetpoints {
                heating_c: 22.0,
                cooling_c: 22.0,
            })
        );
        for pair in [
            ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            },
            ThermalSetpoints {
                heating_c: 21.0,
                cooling_c: 21.0,
            },
        ] {
            assert_eq!(pair.reconcile_inverted_to_midpoint(), None, "{pair:?}");
        }
    }

    /// A non-inverted pair up to a 0.5 C gap prevents simultaneous heating and
    /// cooling eligibility at the default offset: the heating turn-on stays
    /// below the cooling turn-on, so the FSM has a non-empty deadband and
    /// never has both modes eligible at once. Proved at both the 60 s cycling
    /// and 900 s ideal resolutions.
    #[test]
    fn a_narrow_non_inverted_pair_never_overlaps_at_the_default_offset() {
        for time_res in [ChronoDuration::seconds(60), ChronoDuration::seconds(900)] {
            for gap in [0.0, 0.5] {
                let setpoints = ThermalSetpoints {
                    heating_c: 21.0,
                    cooling_c: 21.0 + gap,
                };
                let mut fsm = ThermostatFsm::new(setpoints);
                assert_eq!(fsm.thermostat.min_setpoint_gap_c(), 0.0, "gap {gap}");
                let ((heat_on, heat_off), (cool_on, _)) = fsm.band_edges();
                assert!(
                    heat_on < cool_on,
                    "gap {gap}, {time_res:?}: the heating and cooling bands overlap"
                );
                let mut env = env_with_zone_temp(0.5 * (heat_off + cool_on));
                env.time_res = time_res;
                let mode = fsm.update_mode(&env, ZoneId(1)).unwrap();
                assert_eq!(mode, ThermostatMode::Deadband, "gap {gap}, {time_res:?}");
            }
        }
    }

    #[test]
    fn both_named_setpoints_violating_the_gap_are_rejected() {
        let mut fsm = fsm_20_24();
        // A 0.75 offset requires a 0.5 C gap: a 0.4 gap and an inversion both
        // reject a both-named signal.
        fsm.thermostat.deadband_offset = 0.75;
        for (h, c) in [(23.0, 23.4), (30.0, 25.0)] {
            let err = assert_rejected_without_state_change(
                &mut fsm,
                &thermal_setpoint(Some(h), Some(c), None),
            );
            assert!(err.to_string().contains("gap"), "{err}");
        }
        let err = assert_rejected_without_state_change(
            &mut fsm,
            &hares_types::ControlSignal::ThermalSetpointDelta {
                heating_delta_c: Some(2.0),
                cooling_delta_c: Some(-2.0),
            },
        );
        assert!(err.to_string().contains("gap"), "{err}");
    }

    #[test]
    fn an_unbanded_signal_falls_back_to_the_configured_minimum_gap() {
        let mut fsm = fsm_20_24();
        // A banded event installs its own band for the pair it carries. At the
        // default offset the analytical minimum is zero, so a later signal
        // without a band answers to that minimum, not the event band.
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(21.0), None, Some(2.0)))
            .expect("the banded event applies");
        assert_eq!(fsm.thermostat.min_setpoint_gap_c(), 0.0);

        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(20.0), Some(21.0), None))
            .expect("the unbanded signal answers to the configured minimum gap");
        assert_eq!(
            fsm.runtime_setpoints,
            Some(RuntimeSetpointOverride {
                heating_c: Some(20.0),
                cooling_c: Some(21.0),
                deadband_c: Some(2.0),
            })
        );
    }

    #[test]
    fn an_unbanded_signal_answers_to_a_configured_explicit_band() {
        let mut fsm = fsm_20_24();
        // An explicit configured band outlives every signal, so an unbanded
        // signal below it is rejected against the configured band.
        fsm.set_configured_explicit_band_c(Some(1.0));
        let err = assert_rejected_without_state_change(
            &mut fsm,
            &thermal_setpoint(Some(20.0), Some(20.5), None),
        );
        assert!(
            err.to_string().contains("required deadband 1"),
            "the configured explicit band is the rejection reason: {err}"
        );
    }

    #[test]
    fn deadband_offset_above_half_scales_the_live_hysteresis_gap() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.deadband_offset = 0.75;
        // A banded event installs its 2 C band as the live hysteresis; the
        // 0.75 offset then requires exactly (2*0.75 - 1) * 2 = 1 C from a
        // later unbanded signal.
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(21.0), None, Some(2.0)))
            .expect("the banded event applies");
        assert_eq!(fsm.thermostat.min_setpoint_gap_c(), 1.0);

        let err = assert_rejected_without_state_change(
            &mut fsm,
            &thermal_setpoint(Some(20.0), Some(20.8), None),
        );
        assert!(
            err.to_string().contains("required deadband 1"),
            "the live hysteresis scales the minimum gap: {err}"
        );
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(20.0), Some(21.0), None))
            .expect("a pair at the scaled minimum is accepted");
    }

    #[test]
    fn a_gap_equal_to_the_required_deadband_is_accepted_unchanged() {
        let mut fsm = fsm_20_24();
        // Offset 0.75 requires 0.5 C; a pair exactly 0.5 apart is accepted as
        // written.
        fsm.thermostat.deadband_offset = 0.75;
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(21.0), Some(21.5), None))
            .unwrap();
        assert_eq!(
            fsm.runtime_setpoints,
            Some(RuntimeSetpointOverride {
                heating_c: Some(21.0),
                cooling_c: Some(21.5),
                deadband_c: None,
            })
        );
    }

    #[test]
    fn a_named_heating_setpoint_pushes_the_unnamed_cooling_setpoint() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.deadband_offset = 0.75;
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            heating_c: Some(22.0),
            cooling_c: Some(23.0),
            ..ScheduleSetpoints::default()
        });
        // Heating 23 by delta against cooling 23: the named heating stays and
        // the cooling setpoint moves to keep the required 0.5 C gap.
        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(1.0),
            cooling_delta_c: None,
        })
        .unwrap();
        let effective = fsm.effective_setpoints();
        assert_eq!(effective.heating_c, 23.0);
        assert_eq!(effective.cooling_c, 23.5);
        assert_eq!(fsm.setpoint_violation_count, 1);
    }

    #[test]
    fn a_named_cooling_setpoint_is_honoured_and_pushes_heating_down() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.deadband_offset = 0.75;
        // A pre-cool to 20.3 against heating 20: the named cooling setpoint
        // holds and heating moves down to keep the required 0.5 C gap.
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(None, Some(20.3), None))
            .unwrap();
        let effective = fsm.effective_setpoints();
        assert_eq!(effective.cooling_c, 20.3);
        assert_eq!(effective.heating_c, 19.8);

        // With a named band, the gap is that band and it becomes the
        // hysteresis.
        let mut fsm = fsm_20_24();
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(None, Some(21.0), Some(0.5)))
            .unwrap();
        let effective = fsm.effective_setpoints();
        assert_eq!(effective.cooling_c, 21.0);
        assert_eq!(effective.heating_c, 20.0);
        assert_eq!(fsm.thermostat.hysteresis_c, 0.5);
        assert_eq!(fsm.setpoint_violation_count, 0);
    }

    #[test]
    fn named_deadband_below_a_thermostat_band_is_rejected_without_state_change() {
        let mut fsm = fsm_20_24();
        for db in [0.0, -0.0, 5e-324, f64::MIN_POSITIVE, 1e-17, 1e-16, f64::NAN] {
            assert_rejected_without_state_change(
                &mut fsm,
                &thermal_setpoint(Some(21.0), None, Some(db)),
            );
        }
    }

    #[test]
    fn release_form_carrying_a_deadband_is_rejected_without_state_change() {
        let mut fsm = fsm_20_24();
        for db in [0.0, 1.0, 5.0] {
            assert_rejected_without_state_change(&mut fsm, &thermal_setpoint(None, None, Some(db)));
        }
    }

    #[test]
    fn reconciliation_keeps_the_named_axis_and_opens_the_gap_on_the_other() {
        // Heating named at 25 C against an unnamed cooling axis seeded at
        // 25.5556: the cooling axis opens the required 1 C gap, the named
        // axis stays.
        let kept = ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 25.5556,
        }
        .reconcile_for_deadband_keeping_named(1.0, true, false)
        .expect("the one-named case reconciles");
        assert_eq!(kept.heating_c, 25.0);
        assert_eq!(kept.cooling_c, 26.0);

        // Cooling named: the heating axis opens the gap.
        let kept = ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 25.5556,
        }
        .reconcile_for_deadband_keeping_named(1.0, false, true)
        .expect("the one-named case reconciles");
        assert_eq!(kept.heating_c, 24.5556);
        assert_eq!(kept.cooling_c, 25.5556);

        // No axis named: the midpoint re-center, exactly
        // `reconcile_for_deadband`'s behavior.
        let recentred = ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 25.5556,
        }
        .reconcile_for_deadband_keeping_named(1.0, false, false)
        .expect("the unnamed case re-centers");
        assert_eq!(recentred, recentred.reconcile_for_deadband(1.0));

        // A pair already outside the gap passes through untouched.
        let wide = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        };
        assert_eq!(
            wide.reconcile_for_deadband_keeping_named(1.0, true, false)
                .expect("a wide pair passes through"),
            wide
        );
    }

    /// Both axes named and the gap below the deadband: the error the
    /// control tier's both-named rule raises, not a re-center. Named
    /// constants never move, so there is no axis to open the gap on.
    #[test]
    fn a_both_named_deadband_violation_is_an_error_naming_both_constants() {
        let err = ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 25.0,
        }
        .reconcile_for_deadband_keeping_named(1.0, true, true)
        .expect_err("both named at a 0 C gap cannot reconcile");
        let message = err.to_string();
        assert!(
            message.contains("25") && message.contains("heating") && message.contains("cooling"),
            "the error names both constants: {message}"
        );
        assert!(
            message.contains("required deadband 1"),
            "the error names the required deadband: {message}"
        );

        // A both-named pair inside the band reconciles to itself.
        let wide = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        };
        assert_eq!(
            wide.reconcile_for_deadband_keeping_named(1.0, true, true)
                .expect("a wide pair passes through"),
            wide
        );
    }

    #[test]
    fn release_form_hands_control_back_without_touching_anything_else() {
        let base = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        };
        let mut fsm = ThermostatFsm::new(base);
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(None, None, None))
            .unwrap();
        let effective = fsm.effective_setpoints();
        assert_eq!(effective.heating_c, 20.0);
        assert_eq!(effective.cooling_c, 24.0);
        assert_eq!(
            fsm.runtime_setpoints,
            Some(RuntimeSetpointOverride::default())
        );
        assert_eq!(fsm.setpoint_violation_count, 0);
    }

    /// The band a named signal sets is part of the event, so the release
    /// hands back the configured band with the schedule.
    #[test]
    fn the_release_restores_the_configured_band() {
        let mut fsm = fsm_20_24();
        let configured = fsm.thermostat.hysteresis_c;
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(18.0), None, Some(0.25)))
            .unwrap();
        assert_eq!(fsm.thermostat.hysteresis_c, 0.25);
        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::thermal_release())
            .unwrap();
        assert_eq!(fsm.effective_setpoints().heating_c, 20.0);
        assert_eq!(fsm.thermostat.hysteresis_c, configured);
    }

    /// Under a schedule narrower than the required gap, the release installs
    /// no override: it is never pushed like a one-axis signal.
    #[test]
    fn a_release_under_a_narrow_schedule_installs_nothing() {
        let mut fsm = fsm_20_24();
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            heating_c: Some(22.0),
            cooling_c: Some(23.0),
            ..ScheduleSetpoints::default()
        });
        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::thermal_release())
            .unwrap();
        assert_eq!(
            fsm.runtime_setpoints,
            Some(RuntimeSetpointOverride::default())
        );
        assert_eq!(fsm.setpoint_violation_count, 0);
    }

    #[test]
    fn apply_thermal_setpoint_signal_accepts_valid_setpoints() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });
        let result =
            fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(22.0),
                deadband_c: None,
            });
        assert!(result.is_ok());
        assert!(result.unwrap()); // signal was handled
        assert_eq!(fsm.runtime_setpoints.unwrap().heating_c, Some(18.0));
        assert_eq!(fsm.runtime_setpoints.unwrap().cooling_c, Some(22.0));
    }

    /// The duty fraction's band anchors the zero-delivery edge at each
    /// axis setpoint (the target the ideal solve holds) and keeps the
    /// call edge as the full-delivery edge.
    #[test]
    fn duty_bands_anchor_the_zero_edge_at_the_setpoints() {
        let fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });
        // Defaults: hysteresis 1.0 C, offset 0.2. The call edges sit at
        // 19.2 (heating turn-on) and 24.8 (cooling turn-on).
        assert_eq!(fsm.duty_bands(), ((20.0, 19.2), (24.0, 24.8)));
    }

    #[test]
    fn apply_thermal_setpoint_signal_returns_false_for_unrelated_signal() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });
        let result = fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::DutyCycle {
            on_fraction: 1.0,
            period_s: None,
            component: None,
        });
        assert!(result.is_ok());
        assert!(!result.unwrap()); // signal was NOT handled
    }

    pub(in crate::hvac) fn env_with_zone_temp(temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                .unwrap(),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// A banded signal installs its band as the live hysteresis, whose
    /// analytical minimum governs the runtime cross-tier check. A schedule
    /// pair below that minimum counts; the banded signal's own valid pair
    /// does not.
    #[test]
    fn the_cross_tier_check_uses_the_live_analytical_minimum() {
        let env = env_with_zone_temp(21.0);
        let mut fsm = fsm_20_24();
        // The band-setting signal: hysteresis 10 in force, the pair one
        // band wide.
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(21.0), None, Some(10.0)))
            .expect("the signal applies");
        let mode = fsm.update_mode_at(&env, 21.0).expect("the mode updates");
        assert_eq!(mode, ThermostatMode::Deadband);
        assert_eq!(
            fsm.cross_tier_deadband_events, 0,
            "the signal's own pair answers to the band it set"
        );

        // The schedule-resolved pair below the configured hysteresis's
        // analytical minimum (0.5 at offset 0.75) counts.
        let mut fsm = fsm_20_24();
        fsm.thermostat.deadband_offset = 0.75;
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            heating_c: Some(22.0),
            cooling_c: Some(22.3),
            ..ScheduleSetpoints::default()
        });
        fsm.update_mode_at(&env, 21.0).expect("the mode updates");
        assert_eq!(
            fsm.cross_tier_deadband_events, 1,
            "the schedule's narrow pair counts"
        );
        let (heating, cooling, required) = fsm
            .take_cross_tier_warning()
            .expect("the first collision parks the pair");
        assert_eq!((heating, cooling, required), (22.0, 22.3, 0.5));
    }

    #[test]
    fn configured_hysteresis_below_a_thermostat_band_is_rejected() {
        let env = env_with_zone_temp(21.0);
        for hysteresis_c in [0.0, 5e-324, 1e-17, 1e-16, 0.05, f64::NAN, 11.0] {
            let mut config = ThermostatConfig {
                hysteresis_c,
                ..ThermostatConfig::default()
            };
            assert!(config.validate(&env).is_err(), "{hysteresis_c}");
        }
    }

    #[test]
    fn minimum_cycle_time_ignores_the_civil_dst_offset() {
        let mut env = env_with_zone_temp(25.0);
        env.dst_offset_secs = 3600;
        let mut fsm = fsm_20_24();
        fsm.thermostat.min_cycle_time_s = 300.0;
        fsm.set_mode(
            ThermostatMode::Heating,
            env.current_time - ChronoDuration::seconds(60),
        );

        let mode = fsm.update_mode_at(&env, 25.0).unwrap();

        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "a civil-only hour must not satisfy the standard-time cycle guard"
        );
    }

    #[test]
    fn minimum_on_time_ignores_the_civil_dst_offset() {
        let mut env = env_with_zone_temp(25.0);
        env.dst_offset_secs = 3600;
        let mut fsm = fsm_20_24();
        fsm.min_on_time_s = 300.0;
        fsm.set_mode(
            ThermostatMode::Heating,
            env.current_time - ChronoDuration::seconds(60),
        );

        let mode = fsm.update_mode_at(&env, 25.0).unwrap();

        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "a civil-only hour must not satisfy the standard-time minimum on-time"
        );
    }

    #[test]
    fn update_mode_returns_deadband_on_collapsed_deadband() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 21.0,
        });
        fsm.thermostat = ThermostatConfig::default();

        // offset=0.2 (default): heat_turn_on = 25.0 - 1.0*(1.0-0.2) = 24.2
        // cool_turn_on = 21.0 + 1.0*(1.0-0.2) = 21.8
        // heat_turn_on(24.2) >= cool_turn_on(21.8) → collision → Deadband
        let env = env_with_zone_temp(23.0);
        let mode = fsm.update_mode(&env, ZoneId(1)).unwrap();
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    #[test]
    fn update_mode_returns_heating_with_valid_deadband() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 21.0,
            cooling_c: 23.0,
        });
        fsm.thermostat = ThermostatConfig::default();

        // offset=0.2 (default): heat_turn_on = 21.0 - 1.0*(1.0-0.2) = 20.2
        // cool_turn_on = 23.0 + 1.0*(1.0-0.2) = 23.8
        // heat_turn_on(20.2) < cool_turn_on(23.8), zone_temp=19.0 < 20.2 → Heating
        let env = env_with_zone_temp(19.0);
        let mode = fsm.update_mode(&env, ZoneId(1)).unwrap();
        assert_eq!(mode, ThermostatMode::Heating);
    }

    #[test]
    fn update_mode_returns_deadband_on_runtime_inverted_setpoints() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });
        fsm.thermostat = ThermostatConfig::default();
        // Simulate inverted setpoints that bypassed deadband validation
        // through a defect in the dispatch chain.
        fsm.runtime_setpoints = Some(RuntimeSetpointOverride {
            heating_c: Some(25.0),
            cooling_c: Some(21.0),
            deadband_c: None,
        });
        // offset=0.2 (default): heat_turn_on = 25.0 - 1.0*(1.0-0.2) = 24.2
        // cool_turn_on = 21.0 + 1.0*(1.0-0.2) = 21.8
        // heat_turn_on(24.2) >= cool_turn_on(21.8) → collision → Deadband
        let env = env_with_zone_temp(23.0);
        let mode = fsm.update_mode(&env, ZoneId(1)).unwrap();
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    #[test]
    fn update_mode_collapsed_deadband_with_offset_does_not_mask_as_heating() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 21.0,
        });
        let config = ThermostatConfig {
            deadband_offset: 0.2,
            ..Default::default()
        };
        fsm.thermostat = config;

        // heat_turn_on = 25.0 - 1.0*(1.0-0.2) = 25.0 - 0.8 = 24.2
        // cool_turn_on = 21.0 + 1.0*(1.0-0.2) = 21.0 + 0.8 = 21.8
        // heat_turn_on >= cool_turn_on → collision → Deadband
        let env = env_with_zone_temp(23.0);
        let mode = fsm.update_mode(&env, ZoneId(1)).unwrap();
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    // -- ThermostatSetpointState tiers ------------------------------------

    fn heating_axes() -> ThermostatAxes {
        ThermostatAxes::One(ThermostatAxis::Heating)
    }

    #[test]
    fn setpoint_state_reports_the_scheduled_tier_before_runtime_and_dr() {
        let mut fsm = fsm_20_24();
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            heating_c: Some(19.0),
            cooling_c: Some(26.0),
            ..ScheduleSetpoints::default()
        });
        let state = fsm.setpoint_state(ThermostatAxes::Both, DrSetpoint::Inactive);
        assert_eq!(state.scheduled_heating_c, Some(19.0));
        assert_eq!(state.scheduled_cooling_c, Some(26.0));
        assert_eq!(state.runtime_heating_c, None);
        assert_eq!(state.runtime_cooling_c, None);
        assert_eq!(state.effective_heating_c(), Some(19.0));
        assert_eq!(state.effective_cooling_c(), Some(26.0));
    }

    #[test]
    fn setpoint_state_reports_none_on_unserved_axes() {
        let state = fsm_20_24().setpoint_state(heating_axes(), DrSetpoint::Inactive);
        assert_eq!(state.scheduled_heating_c, Some(20.0));
        assert_eq!(state.scheduled_cooling_c, None);
        assert_eq!(state.runtime_cooling_c, None);
        assert_eq!(state.effective_cooling_c(), None);
    }

    #[test]
    fn setpoint_state_reports_a_valid_zero_runtime_override() {
        let mut fsm = fsm_20_24();
        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(0.0), None, None))
            .unwrap();
        let state = fsm.setpoint_state(heating_axes(), DrSetpoint::Inactive);
        assert_eq!(state.runtime_heating_c, Some(0.0));
        assert_eq!(state.effective_heating_c(), Some(0.0));
    }

    #[test]
    fn setpoint_state_preserves_disabled_sentinels_and_maps_them_to_none() {
        let mut fsm = fsm_20_24();
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            no_space_heating: true,
            no_space_cooling: true,
            ..ScheduleSetpoints::default()
        });
        let state = fsm.setpoint_state(ThermostatAxes::Both, DrSetpoint::Inactive);
        assert_eq!(state.scheduled_heating_c, Some(HEATING_DISABLED_SETPOINT_C));
        assert_eq!(state.scheduled_cooling_c, Some(COOLING_DISABLED_SETPOINT_C));
        assert_eq!(state.effective_heating_c(), None);
        assert_eq!(state.effective_cooling_c(), None);

        let runtime_disabled = ThermostatSetpointState {
            scheduled_heating_c: Some(20.0),
            scheduled_cooling_c: Some(24.0),
            runtime_heating_c: Some(HEATING_DISABLED_SETPOINT_C),
            runtime_cooling_c: Some(COOLING_DISABLED_SETPOINT_C),
        };
        assert_eq!(runtime_disabled.effective_heating_c(), None);
        assert_eq!(runtime_disabled.effective_cooling_c(), None);
    }

    #[test]
    fn a_scheduled_dr_offset_composes_onto_the_scheduled_tier() {
        let mut fsm = fsm_20_24();
        // The explicit override the schedule-based rule ignores for the step.
        fsm.runtime_setpoints = Some(RuntimeSetpointOverride {
            heating_c: Some(18.0),
            cooling_c: None,
            deadband_c: None,
        });
        let state = fsm.setpoint_state(
            heating_axes(),
            DrSetpoint::on_scheduled_tier(ThermostatAxis::Heating, -2.0),
        );
        assert_eq!(state.scheduled_heating_c, Some(20.0));
        assert_eq!(state.runtime_heating_c, Some(18.0));
        assert_eq!(state.effective_heating_c(), Some(18.0));
    }

    #[test]
    fn an_effective_dr_offset_composes_onto_the_effective_tier() {
        let mut fsm = fsm_20_24();
        fsm.runtime_setpoints = Some(RuntimeSetpointOverride {
            heating_c: Some(18.0),
            cooling_c: None,
            deadband_c: None,
        });
        let state = fsm.setpoint_state(
            heating_axes(),
            DrSetpoint::on_effective_tier(ThermostatAxis::Heating, -2.0),
        );
        assert_eq!(state.runtime_heating_c, Some(16.0));
        assert_eq!(state.effective_heating_c(), Some(16.0));
    }

    #[test]
    fn a_dr_offset_never_shifts_a_disabled_sentinel() {
        let mut fsm = fsm_20_24();
        fsm.schedule_setpoints = Some(ScheduleSetpoints {
            no_space_heating: true,
            ..ScheduleSetpoints::default()
        });
        let state = fsm.setpoint_state(
            heating_axes(),
            DrSetpoint::on_scheduled_tier(ThermostatAxis::Heating, -2.0),
        );
        assert_eq!(state.runtime_heating_c, Some(HEATING_DISABLED_SETPOINT_C));
        assert_eq!(state.effective_heating_c(), None);
    }

    #[test]
    fn a_zero_dr_offset_is_inactive() {
        assert_eq!(
            DrSetpoint::on_scheduled_tier(ThermostatAxis::Heating, 0.0),
            DrSetpoint::Inactive
        );
        assert_eq!(
            DrSetpoint::on_effective_tier(ThermostatAxis::Cooling, 0.0),
            DrSetpoint::Inactive
        );
    }

    /// The reads a stateful source has drawn, so a test can prove the schedule
    /// pair resolves once per preparation rather than once per read.
    fn source_read_count(source: &ScheduleSource) -> u64 {
        match source {
            ScheduleSource::Shared { cursor, .. } => *cursor as u64,
            ScheduleSource::Stochastic { draw_count, .. } => *draw_count,
            ScheduleSource::TimeWindows { rng_state, .. } => rng_state
                .as_ref()
                .map(|state| state.draw_count)
                .unwrap_or(0),
            // `ScheduleSource` is `#[non_exhaustive]`: a source shape added
            // upstream draws no stateful read this helper counts.
            _ => 0,
        }
    }

    fn shared_setpoint_source(value: f64) -> ScheduleSource {
        ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![value, value + 0.5, value + 1.0, value + 1.5]),
            cursor: 0,
            boundary: hares_types::BoundaryPolicy::Clamp,
        }
    }

    fn stochastic_setpoint_source(mean: f64) -> ScheduleSource {
        ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Gaussian { mean, std_dev: 0.1 },
            seed: [7_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([7_u8; 32]),
            clamp_min: None,
            clamp_max: None,
        }
    }

    fn noisy_time_windows_setpoint_source(value: f64) -> ScheduleSource {
        ScheduleSource::noisy_time_windows(
            vec![hares_types::TimeWindow::with_noise(
                hares_types::DayFilter::Any,
                0,
                1440,
                value,
                hares_types::DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 0.1,
                },
                None,
                None,
            )],
            None,
            [3_u8; 32],
        )
    }

    /// A prepared schedule source is read once for the pair preview and commit
    /// share at one timestamp, and again only when the committing pass runs
    /// without an intervening preparation (the consume-on-commit contract).
    #[test]
    fn prepared_sources_are_read_once_across_preview_and_commit() {
        let cases = [
            (
                "Shared",
                shared_setpoint_source(21.0),
                shared_setpoint_source(24.0),
            ),
            (
                "Stochastic",
                stochastic_setpoint_source(21.0),
                stochastic_setpoint_source(24.0),
            ),
            (
                "noisy TimeWindows",
                noisy_time_windows_setpoint_source(21.0),
                noisy_time_windows_setpoint_source(24.0),
            ),
        ];
        for (name, heating_source, cooling_source) in cases {
            let mut fsm = fsm_20_24();
            fsm.heating_setpoint_source = Some(heating_source);
            fsm.cooling_setpoint_source = Some(cooling_source);
            let env = env_with_zone_temp(19.0);

            let preview = fsm.preview_mode_at(&env, 19.0).expect("preview resolves");
            assert_eq!(preview, ThermostatMode::Heating, "{name}");
            assert_eq!(
                source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
                1,
                "{name}: the preview resolves the heating schedule once"
            );
            assert_eq!(
                source_read_count(fsm.cooling_setpoint_source.as_ref().expect("source")),
                1,
                "{name}: the preview resolves the cooling schedule once"
            );

            let committed = fsm.update_mode_at(&env, 19.0).expect("commit resolves");
            assert_eq!(committed, ThermostatMode::Heating, "{name}");
            assert_eq!(
                source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
                1,
                "{name}: the commit reuses the prepared heating schedule"
            );
            assert_eq!(
                source_read_count(fsm.cooling_setpoint_source.as_ref().expect("source")),
                1,
                "{name}: the commit reuses the prepared cooling schedule"
            );

            fsm.update_mode_at(&env, 19.0)
                .expect("a second direct commit resolves");
            assert_eq!(
                source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
                2,
                "{name}: consuming the marker re-reads heating on the next direct commit"
            );
            assert_eq!(
                source_read_count(fsm.cooling_setpoint_source.as_ref().expect("source")),
                2,
                "{name}: consuming the marker re-reads cooling on the next direct commit"
            );
        }
    }

    #[test]
    fn preparation_rereads_when_monotonic_time_advances_through_repeated_civil_time() {
        let mut fsm = fsm_20_24();
        fsm.heating_setpoint_source = Some(shared_setpoint_source(21.0));
        let mut env = env_with_zone_temp(19.0);
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 11, 1, 1, 30, 0)
            .single()
            .expect("valid");
        env.dst_offset_secs = 3600;
        let repeated_civil_time = env.civil_time().naive_local();

        fsm.ensure_profile_setpoints(&env)
            .expect("the first preparation resolves");
        env.current_time += ChronoDuration::hours(1);
        env.dst_offset_secs = 0;
        assert_eq!(env.civil_time().naive_local(), repeated_civil_time);

        fsm.ensure_profile_setpoints(&env)
            .expect("a new monotonic instant prepares again");

        assert_eq!(
            source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
            2,
            "the repeated civil hour must not suppress the next monotonic step's read"
        );
    }

    /// The preview shares the pure decision the commit takes and leaves every
    /// committed field and warning latch untouched.
    #[test]
    fn preview_matches_the_pure_evaluation_without_committing_state() {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 25.0,
            cooling_c: 21.0,
        });
        fsm.thermostat = ThermostatConfig::default();
        fsm.cross_tier_deadband_events = 3;
        let env = env_with_zone_temp(23.0);

        let before = fsm.clone();
        let setpoints = fsm.effective_setpoints();
        let evaluated = fsm.evaluate_mode_at(env.current_time, 23.0, &setpoints);
        let preview = fsm.preview_mode_at(&env, 23.0).expect("preview resolves");

        assert_eq!(preview, evaluated.next_mode);
        assert_eq!(preview, ThermostatMode::Deadband);
        assert_eq!(fsm.mode, before.mode);
        assert_eq!(fsm.mode_start_at, before.mode_start_at);
        assert_eq!(fsm.last_mode_switch_at, before.last_mode_switch_at);
        assert_eq!(
            fsm.cross_tier_deadband_events,
            before.cross_tier_deadband_events
        );
        assert_eq!(fsm.cross_tier_warned, before.cross_tier_warned);
        assert_eq!(
            fsm.pending_cross_tier_warning,
            before.pending_cross_tier_warning
        );
        assert_eq!(
            fsm.deadband_collision_warned,
            before.deadband_collision_warned
        );
        #[cfg(feature = "observe")]
        assert_eq!(
            fsm.deadband_collision_count,
            before.deadband_collision_count
        );
    }

    /// A pair whose heating source succeeds and cooling source fails is not
    /// preparation: the marker stays unset and the committing pass re-reads.
    #[test]
    fn a_partial_schedule_failure_leaves_preparation_incomplete() {
        let mut fsm = fsm_20_24();
        fsm.heating_setpoint_source = Some(ScheduleSource::Constant(21.0));
        fsm.cooling_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(Vec::<f64>::new()),
            cursor: 0,
            boundary: hares_types::BoundaryPolicy::Clamp,
        });
        let env = env_with_zone_temp(19.0);

        fsm.ensure_profile_setpoints(&env)
            .expect_err("the cooling source fails after the heating source succeeds");
        assert!(
            fsm.profile_setpoints_resolved_at.is_none(),
            "a partial pair is not preparation"
        );

        fsm.update_mode_at(&env, 19.0)
            .expect_err("the committing pass re-reads rather than trusting the failed pair");
    }

    /// Repeated preparation at one timestamp is idempotent, and both the
    /// explicit clear and the schedule-source reset drop the marker.
    #[test]
    fn repeated_preparation_is_idempotent_and_clearable() {
        let mut fsm = fsm_20_24();
        fsm.heating_setpoint_source = Some(shared_setpoint_source(21.0));
        let env = env_with_zone_temp(19.0);

        fsm.ensure_profile_setpoints(&env)
            .expect("the first preparation resolves");
        assert_eq!(
            source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
            1
        );
        assert_eq!(fsm.profile_setpoints_resolved_at, Some(env.current_time));

        fsm.ensure_profile_setpoints(&env)
            .expect("the repeated preparation is idempotent");
        assert_eq!(
            source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
            1,
            "the same timestamp is not re-read"
        );

        fsm.clear_control_preparation();
        assert!(fsm.profile_setpoints_resolved_at.is_none());
        fsm.ensure_profile_setpoints(&env)
            .expect("clearing forces a fresh resolution");
        assert_eq!(
            source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
            2
        );

        fsm.reset_schedule_sources();
        assert!(fsm.profile_setpoints_resolved_at.is_none());
        assert_eq!(
            source_read_count(fsm.heating_setpoint_source.as_ref().expect("source")),
            0,
            "the reset rewinds the source and drops the marker"
        );
    }

    #[test]
    fn thermostat_schedule_column_sources_report_and_remap_named_indices() {
        let mut fsm = fsm_20_24();
        fsm.heating_setpoint_source = Some(ScheduleSource::ColumnRef {
            col_idx: 2,
            boundary: hares_types::BoundaryPolicy::Clamp,
        });
        fsm.cooling_setpoint_source = Some(ScheduleSource::ColumnRef {
            col_idx: 5,
            boundary: hares_types::BoundaryPolicy::Clamp,
        });

        assert_eq!(fsm.schedule_column_indices(), vec![2, 5]);
        let missing = [ScheduleColumnRemap { from: 3, to: 7 }];
        assert!(!fsm.remap_schedule_columns(&missing));
        assert_eq!(
            fsm.schedule_column_indices(),
            vec![2, 5],
            "an unmatched remap leaves every source index unchanged"
        );

        let remaps = [
            ScheduleColumnRemap { from: 2, to: 4 },
            ScheduleColumnRemap { from: 5, to: 7 },
        ];
        assert!(fsm.remap_schedule_columns(&remaps));
        assert_eq!(fsm.schedule_column_indices(), vec![4, 7]);
    }

    #[test]
    fn configured_and_event_band_provenance_survives_updates_until_release() {
        let mut fsm = fsm_20_24();
        assert_eq!(fsm.configured_hysteresis_c(), 1.0);
        assert_eq!(fsm.thermostat.hysteresis_c, 1.0);

        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(18.0), None, Some(2.0)))
            .expect("a banded setpoint applies");
        assert_eq!(fsm.thermostat.hysteresis_c, 2.0);
        assert_eq!(
            fsm.runtime_setpoints
                .expect("override installed")
                .deadband_c,
            Some(2.0)
        );

        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(19.0), None, None))
            .expect("an unbanded setpoint preserves the event band");
        assert_eq!(fsm.thermostat.hysteresis_c, 2.0);
        assert_eq!(
            fsm.runtime_setpoints
                .expect("override installed")
                .deadband_c,
            Some(2.0)
        );

        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(0.5),
            cooling_delta_c: None,
        })
        .expect("a delta preserves the event band");
        assert_eq!(fsm.thermostat.hysteresis_c, 2.0);
        assert_eq!(
            fsm.runtime_setpoints
                .expect("override installed")
                .deadband_c,
            Some(2.0)
        );

        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::thermal_release())
            .expect("the release clears the event band");
        assert_eq!(fsm.thermostat.hysteresis_c, 1.0);
        assert_eq!(
            fsm.runtime_setpoints
                .expect("release override installed")
                .deadband_c,
            None
        );
    }

    #[test]
    fn live_configured_band_update_follows_provenance() {
        let mut fsm = fsm_20_24();
        fsm.apply_configured_hysteresis_c(1.5);
        assert_eq!(fsm.configured_hysteresis_c(), 1.5);
        assert_eq!(fsm.thermostat.hysteresis_c, 1.5);

        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(18.0), None, Some(2.5)))
            .expect("an event band applies");
        assert_eq!(fsm.thermostat.hysteresis_c, 2.5);

        fsm.apply_configured_hysteresis_c(0.8);
        assert_eq!(fsm.configured_hysteresis_c(), 0.8);
        assert_eq!(
            fsm.thermostat.hysteresis_c, 2.5,
            "an explicit event band survives a live configured-band change"
        );

        fsm.apply_thermal_setpoint_signal(&hares_types::ControlSignal::thermal_release())
            .expect("the release restores the updated configured band");
        assert_eq!(fsm.thermostat.hysteresis_c, 0.8);

        fsm.apply_thermal_setpoint_signal(&thermal_setpoint(Some(19.0), None, None))
            .expect("a setpoint-only override carries no event band");
        fsm.apply_configured_hysteresis_c(1.2);
        assert_eq!(fsm.configured_hysteresis_c(), 1.2);
        assert_eq!(
            fsm.thermostat.hysteresis_c, 1.2,
            "a setpoint-only override follows the new configured band"
        );
    }

    #[test]
    fn unchanged_configured_band_preserves_ideal_implicit_provenance() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.band_class = ThermostatBandClass::Ideal;
        assert!(!fsm.has_explicit_configured_band());

        fsm.apply_configured_hysteresis_c(fsm.configured_hysteresis_c());
        assert!(
            !fsm.has_explicit_configured_band(),
            "repeating the current configured band must not establish explicit Ideal provenance"
        );

        fsm.apply_configured_hysteresis_c(1.5);
        assert!(
            fsm.has_explicit_configured_band(),
            "an actual configured-band transition must establish explicit Ideal provenance"
        );
    }

    #[test]
    fn live_configured_band_update_replaces_the_explicit_setpoint_gap() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.band_class = ThermostatBandClass::Ideal;
        fsm.set_configured_explicit_band_c(Some(1.0));
        fsm.apply_configured_hysteresis_c(2.0);

        let err = assert_rejected_without_state_change(
            &mut fsm,
            &thermal_setpoint(Some(20.0), Some(21.5), None),
        );
        assert!(
            err.to_string().contains("required deadband 2"),
            "the live configured band replaces the old explicit gap: {err}"
        );
    }

    #[test]
    fn restored_configured_band_replaces_the_explicit_setpoint_gap() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.band_class = ThermostatBandClass::Ideal;
        fsm.set_configured_explicit_band_c(Some(1.0));
        fsm.restore_band_state(2.0, 2.0, None)
            .expect("a consistent configured band restores");

        let err = assert_rejected_without_state_change(
            &mut fsm,
            &thermal_setpoint(Some(20.0), Some(21.5), None),
        );
        assert!(
            err.to_string().contains("required deadband 2"),
            "the restored configured band replaces the old explicit gap: {err}"
        );
    }

    #[test]
    fn validate_configured_hysteresis_candidate_checks_band_range_and_gap_without_moving_setpoints()
    {
        let cycling = fsm_20_24();
        for invalid in [0.0, 0.05, 11.0, f64::NAN, f64::INFINITY] {
            let err = cycling
                .validate_configured_hysteresis_candidate(invalid)
                .expect_err("a band outside the cycling range is rejected");
            assert!(
                matches!(err, HaresError::ThermostatBand { .. }),
                "{invalid}: {err:?}"
            );
        }
        for valid in [0.1, 1.0, 10.0] {
            cycling
                .validate_configured_hysteresis_candidate(valid)
                .expect("a band inside the cycling range passes");
        }
        let before = cycling.clone();
        assert_band_state_unchanged(&cycling, &before);

        let mut ideal = fsm_20_24();
        ideal.thermostat.band_class = ThermostatBandClass::Ideal;
        for valid in [0.0, 1.0, 10.0] {
            ideal
                .validate_configured_hysteresis_candidate(valid)
                .expect("a band inside the ideal range passes");
        }
        for invalid in [-0.1, 11.0, f64::NAN] {
            let err = ideal
                .validate_configured_hysteresis_candidate(invalid)
                .expect_err("a band outside the ideal range is rejected");
            assert!(
                matches!(err, HaresError::ThermostatBand { .. }),
                "{invalid}: {err:?}"
            );
        }

        let mut narrow = fsm_20_24();
        narrow.thermostat.deadband_offset = 0.75;
        narrow.static_setpoints = ThermalSetpoints {
            heating_c: 21.0,
            cooling_c: 21.3,
        };
        let before = narrow.clone();
        let err = narrow
            .validate_configured_hysteresis_candidate(1.0)
            .expect_err("a candidate requiring 0.5 C rejects a 0.3 C pair");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_band_state_unchanged(&narrow, &before);

        narrow
            .validate_configured_hysteresis_candidate(0.5)
            .expect("a candidate requiring 0.25 C accepts the 0.3 C pair");
        assert_band_state_unchanged(&narrow, &before);

        let mut scheduled_narrow = fsm_20_24();
        scheduled_narrow.thermostat.deadband_offset = 0.75;
        scheduled_narrow.schedule_setpoints = Some(ScheduleSetpoints {
            heating_c: Some(22.0),
            cooling_c: Some(22.3),
            ..ScheduleSetpoints::default()
        });
        let before = scheduled_narrow.clone();
        let err = scheduled_narrow
            .validate_configured_hysteresis_candidate(1.0)
            .expect_err("the scheduled pair participates in the gap check");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_band_state_unchanged(&scheduled_narrow, &before);
    }

    #[test]
    fn configured_candidate_respects_an_explicit_ideal_setpoint_gap() {
        let mut fsm = fsm_20_24();
        fsm.thermostat.band_class = ThermostatBandClass::Ideal;
        fsm.set_configured_explicit_band_c(Some(1.0));
        fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 21.5,
        };
        let before = fsm.clone();

        let err = fsm
            .validate_configured_hysteresis_candidate(2.0)
            .expect_err(
                "the candidate must not make the current Ideal pair narrower than its band",
            );
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_band_state_unchanged(&fsm, &before);
    }

    fn assert_band_state_unchanged(fsm: &ThermostatFsm, before: &ThermostatFsm) {
        assert_eq!(fsm.static_setpoints, before.static_setpoints);
        assert_eq!(fsm.schedule_setpoints, before.schedule_setpoints);
        assert_eq!(fsm.runtime_setpoints, before.runtime_setpoints);
        assert_eq!(fsm.thermostat, before.thermostat);
        assert_eq!(
            fsm.configured_hysteresis_c(),
            before.configured_hysteresis_c()
        );
    }

    #[test]
    fn restore_band_state_validates_before_mutating() {
        let mut fsm = fsm_20_24();
        fsm.restore_band_state(1.5, 1.5, Some(RuntimeSetpointOverride::default()))
            .expect("a consistent release override restores the configured band");
        assert_eq!(fsm.configured_hysteresis_c(), 1.5);
        assert_eq!(fsm.thermostat.hysteresis_c, 1.5);

        fsm.restore_band_state(
            1.2,
            2.0,
            Some(RuntimeSetpointOverride {
                heating_c: Some(20.0),
                cooling_c: None,
                deadband_c: Some(2.0),
            }),
        )
        .expect("a consistent event band restores");
        assert_eq!(fsm.configured_hysteresis_c(), 1.2);
        assert_eq!(fsm.thermostat.hysteresis_c, 2.0);

        let before = fsm.clone();
        for (configured_c, active_c, event_c) in [
            (0.05, 0.05, None),
            (1.5, 1.5, Some(0.05)),
            (1.5, 2.0, None),
            (1.5, 1.2, Some(2.0)),
        ] {
            let runtime_setpoints = event_c.map(|deadband_c| RuntimeSetpointOverride {
                heating_c: Some(20.0),
                cooling_c: None,
                deadband_c: Some(deadband_c),
            });
            let err = fsm
                .restore_band_state(configured_c, active_c, runtime_setpoints)
                .expect_err("inconsistent or out-of-range bands are rejected");
            assert!(
                matches!(
                    err,
                    HaresError::ThermostatBand { .. } | HaresError::Equipment(_)
                ),
                "{configured_c} {active_c} {event_c:?}: {err:?}"
            );
            assert_eq!(
                fsm.configured_hysteresis_c(),
                before.configured_hysteresis_c()
            );
            assert_eq!(fsm.thermostat.hysteresis_c, before.thermostat.hysteresis_c);
        }
    }

    #[test]
    fn restore_band_state_rejects_an_event_band_on_a_release_override() {
        let mut fsm = fsm_20_24();
        let before = fsm.clone();
        let err = fsm
            .restore_band_state(
                1.0,
                2.0,
                Some(RuntimeSetpointOverride {
                    heating_c: None,
                    cooling_c: None,
                    deadband_c: Some(2.0),
                }),
            )
            .expect_err("a release override cannot retain an event band");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert_eq!(fsm, before);
    }
}
