//! IdealThermostat actor -- external setpoint override control.
//!
//! This actor represents *external user override* behavior -- a person walking
//! to the thermostat and changing the setpoint, putting it on hold, or a
//! smart thermostat program pushing a schedule change. It does NOT replace
//! the equipment's internal schedule; it pushes `ThermalSetpoint` overrides
//! via the control surface, exactly like a human would.
//!
//! # Use Cases
//!
//! - **User override**: "hold at 68°F" until manually cleared
//! - **Smart thermostat program**: "pre-cool before DR event"
//! - **Occupant away mode**: "setback to 60°F while away"
//!
//! # Design Principles
//!
//! 1. Equipment is self-contained with internal schedules (thermostat profiles, etc.)
//! 2. Actors only dispatch `ControlSignal`s -- they never mutate equipment directly
//! 3. When no override is active, emit nothing -- equipment uses its internal schedule
//! 4. Override signals use `PriorityTier::UserOverride` (higher than Schedule)

use std::collections::HashMap;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_equipment::hvac::{ThermalSetpoints, ThermostatConfig};
use hares_types::{
    ControlCapabilities, ControlSignal, EnvironmentState, EquipmentId, HaresError, Telemetry,
    TelemetryField, TelemetrySlotCache, ThermostatBandClass,
};
use serde::{Deserialize, Serialize};

use crate::{Actor, ActorTarget};

/// Thermostat override state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OverrideState {
    /// Override heating setpoint (°C). `None` means no heating override.
    pub heating_setpoint_c: Option<f64>,
    /// Override cooling setpoint (°C). `None` means no cooling override.
    pub cooling_setpoint_c: Option<f64>,
    /// Override deadband (°C). `None` means no deadband override.
    pub deadband_c: Option<f64>,
}

impl OverrideState {
    /// Returns `true` if any override is active.
    pub fn is_active(&self) -> bool {
        self.heating_setpoint_c.is_some()
            || self.cooling_setpoint_c.is_some()
            || self.deadband_c.is_some()
    }

    /// Creates an empty override state (no overrides active).
    pub fn none() -> Self {
        Self::default()
    }

    /// Creates a heating-only override.
    pub fn heating(setpoint_c: f64) -> Self {
        Self {
            heating_setpoint_c: Some(setpoint_c),
            cooling_setpoint_c: None,
            deadband_c: None,
        }
    }

    /// Creates a cooling-only override.
    pub fn cooling(setpoint_c: f64) -> Self {
        Self {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(setpoint_c),
            deadband_c: None,
        }
    }

    /// Creates a dual heating/cooling override.
    ///
    /// # Panics
    ///
    /// Panics if `heating_c > cooling_c`, a strict setpoint inversion.
    pub fn dual(heating_c: f64, cooling_c: f64) -> Self {
        assert!(
            heating_c <= cooling_c,
            "heating setpoint ({heating_c}°C) must not exceed cooling setpoint ({cooling_c}°C)"
        );
        Self {
            heating_setpoint_c: Some(heating_c),
            cooling_setpoint_c: Some(cooling_c),
            deadband_c: None,
        }
    }

    /// Adds a deadband to a setpoint override. A deadband applies only with a
    /// named setpoint: a state carrying one without a setpoint is rejected by
    /// `IdealThermostat::set_override` and fails the step in `decide()`.
    pub fn with_deadband(mut self, deadband_c: f64) -> Self {
        self.deadband_c = Some(deadband_c);
        self
    }

    /// The `ThermalSetpoint` this override dispatches.
    pub fn signal(&self) -> ControlSignal {
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: self.heating_setpoint_c,
            cooling_setpoint_c: self.cooling_setpoint_c,
            deadband_c: self.deadband_c,
        }
    }

    /// Clears all overrides.
    pub fn clear(&mut self) {
        self.heating_setpoint_c = None;
        self.cooling_setpoint_c = None;
        self.deadband_c = None;
    }
}

/// Per-channel slot caches for [`IdealThermostat`]'s hot-loop telemetry
/// writes; a schema-generation mismatch refreshes a cache in place.
#[derive(Debug, Default)]
struct IdealThermostatTelemetryCache {
    heating_setpoint_c: TelemetrySlotCache,
    cooling_setpoint_c: TelemetrySlotCache,
    deadband_c: TelemetrySlotCache,
    setpoint_inversion_rejected: TelemetrySlotCache,
}

/// Actor that pushes external thermostat setpoint overrides to equipment.
///
/// This actor models user-driven thermostat changes (hold mode, away mode,
/// DR pre-conditioning) by dispatching `ThermalSetpoint` signals at
/// `UserOverride` priority.
///
/// # Example
///
/// ```ignore
/// use hares_core::actors::{IdealThermostat, OverrideState};
/// use hares_core::Actor;
///
/// // Create an actor that holds heating at 20°C
/// let mut thermostat = IdealThermostat::new("HVAC")
///     .with_override(OverrideState::heating(20.0));
///
/// // In the dwelling loop, the actor will dispatch the override signal
/// let mut requests = Vec::new();
/// thermostat.decide(&env, &mut requests);
/// assert_eq!(requests.len(), 1);
/// ```
pub struct IdealThermostat {
    /// Actor name derived from the target equipment name.
    name: String,
    /// Current override state.
    override_state: OverrideState,
    /// Pre-allocated dispatch target (avoids per-step Arc construction).
    unit: ActorTarget,
    /// Actor telemetry: observable decision state for diagnostics.
    telemetry: Telemetry,
    /// Per-channel slot caches for the hot-loop telemetry writes, so a
    /// steady-state `decide` resolves each dense slot without hashing its key.
    telemetry_cache: IdealThermostatTelemetryCache,
    /// The thermostat band model the actor validates its setpoint pairs
    /// against: the configured hysteresis and deadband offset. The
    /// required separation is
    /// [`ThermostatConfig::min_setpoint_gap_c`], or the override's own
    /// `deadband_c` when it names one. Defaults to
    /// [`ThermostatConfig::default`] with the ideal band class.
    thermostat: ThermostatConfig,
    /// First deadband-violating override seen in `decide()`: the actor
    /// reports unhealthy and the step fails at the post-decide health check.
    override_violation: Option<String>,
    /// Set when the dwelling holds no equipment by the target name: an
    /// override routed nowhere would leave the equipment on its schedule
    /// while the caller believes the override holds.
    missing_target: Option<String>,
}

impl IdealThermostat {
    /// The declared telemetry: the resolved setpoints and the inversion
    /// flag.
    pub const OUTPUT_VARIABLES: &'static [TelemetryField] = &[
        TelemetryField::temp_c(
            "heating_setpoint_c",
            "The heating setpoint the thermostat dispatched",
        ),
        TelemetryField::temp_c(
            "cooling_setpoint_c",
            "The cooling setpoint the thermostat dispatched",
        ),
        TelemetryField::temp_c(
            "deadband_c",
            "The deadband between the dispatched setpoints",
        ),
        TelemetryField::state_flag(
            "setpoint_inversion_rejected",
            "1 when a setpoint inversion was rejected",
        ),
    ];

    /// Creates a new IdealThermostat actor targeting the named equipment.
    pub fn new(target_name: &str) -> Self {
        // Why: telemetry map stores f64 only (not Option<f64>). Sentinels use 0.0
        // for "unset/no-override" because OverrideState tracks actual setpoint
        // state with Option<f64> — the telemetry values are an output display
        // layer. Consumers that need to distinguish "0.0°C override" from
        // "no override" should read `override_state()` directly.
        let telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
        Self {
            name: format!("IdealThermostat({})", target_name),
            unit: ActorTarget {
                target: DispatchTarget::ByName(target_name.into()),
                required: ControlCapabilities::THERMAL_SETPOINT,
            },
            override_state: OverrideState::default(),
            telemetry,
            telemetry_cache: IdealThermostatTelemetryCache::default(),
            thermostat: ThermostatConfig {
                band_class: ThermostatBandClass::Ideal,
                ..ThermostatConfig::default()
            },
            override_violation: None,
            missing_target: None,
        }
    }

    /// Overrides the actor display name (used in log output and telemetry).
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// Sets the override state.
    pub fn with_override(mut self, state: OverrideState) -> Self {
        self.override_state = state;
        self
    }

    /// Sets a heating override (convenience method).
    pub fn with_heating_setpoint(mut self, setpoint_c: f64) -> Self {
        self.override_state.heating_setpoint_c = Some(setpoint_c);
        self
    }

    /// Sets a cooling override (convenience method).
    pub fn with_cooling_setpoint(mut self, setpoint_c: f64) -> Self {
        self.override_state.cooling_setpoint_c = Some(setpoint_c);
        self
    }

    /// Sets dual heating and cooling overrides (convenience method).
    ///
    /// # Panics
    ///
    /// Panics if `heating_c > cooling_c`, a strict setpoint inversion.
    pub fn with_setpoints(mut self, heating_c: f64, cooling_c: f64) -> Self {
        assert!(
            heating_c <= cooling_c,
            "heating setpoint ({heating_c}°C) must not exceed cooling setpoint ({cooling_c}°C)"
        );
        self.override_state.heating_setpoint_c = Some(heating_c);
        self.override_state.cooling_setpoint_c = Some(cooling_c);
        self
    }

    /// Sets a deadband override (convenience method).
    pub fn with_deadband(mut self, deadband_c: f64) -> Self {
        self.override_state.deadband_c = Some(deadband_c);
        self
    }

    /// Sets the equipment hysteresis (°C) used for setpoint deadband
    /// validation during `decide()`.
    ///
    /// Defaults to 1.0 °C (matching `ThermostatConfig::default`).
    pub fn with_hysteresis(mut self, hysteresis_c: f64) -> Self {
        self.thermostat.hysteresis_c = hysteresis_c;
        self
    }

    /// Sets the deadband offset the required separation is derived from.
    ///
    /// Defaults to 0.2 (matching `ThermostatConfig::default`).
    pub fn with_deadband_offset(mut self, deadband_offset: f64) -> Self {
        self.thermostat.deadband_offset = deadband_offset;
        self
    }

    /// Returns the current override state.
    pub fn override_state(&self) -> &OverrideState {
        &self.override_state
    }

    /// Updates the override state, rejecting a strictly inverted setpoint
    /// pair and any state whose signal the control-signal validator rejects
    /// (a deadband without a named setpoint, a band outside a thermostat's
    /// range). Deadband violations against the actor's configured minimum
    /// separation are caught in `decide()`.
    ///
    /// # Errors
    /// A typed error naming the actor and the rejected state.
    pub fn set_override(&mut self, state: OverrideState) -> Result<(), HaresError> {
        state.signal().validate_numeric_bounds()?;
        if let (Some(heating_c), Some(cooling_c)) =
            (state.heating_setpoint_c, state.cooling_setpoint_c)
            && heating_c > cooling_c
        {
            return Err(HaresError::Dwelling(format!(
                "setpoint inversion in set_override() for IdealThermostat '{}': \
                     heating={heating_c}°C > cooling={cooling_c}°C",
                self.name,
            )));
        }
        self.override_state = state;
        Ok(())
    }

    /// Clears all overrides.
    pub fn clear_override(&mut self) {
        self.override_state.clear();
    }

    /// Returns `true` if any override is currently active.
    pub fn has_override(&self) -> bool {
        self.override_state.is_active()
    }

    /// Returns the target equipment name.
    pub fn target_name(&self) -> &str {
        match &self.unit.target {
            DispatchTarget::ByName(n) => n,
            DispatchTarget::ByEndUse(_) => unreachable!("IdealThermostat always targets by name"),
        }
    }
}

impl Actor for IdealThermostat {
    fn name(&self) -> &str {
        &self.name
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn dispatch_targets(&self) -> &[ActorTarget] {
        std::slice::from_ref(&self.unit)
    }

    fn resolve_equipment_id(&mut self, equipment_id_by_name: &HashMap<String, EquipmentId>) {
        let target = self.target_name();
        self.missing_target = (!equipment_id_by_name.contains_key(target)).then(|| {
            format!(
                "IdealThermostat '{}' targets equipment '{target}', which the dwelling does not hold",
                self.name
            )
        });
    }

    fn healthy(&self) -> bool {
        self.override_violation.is_none() && self.missing_target.is_none()
    }

    fn health_detail(&self) -> Option<&str> {
        self.override_violation
            .as_deref()
            .or(self.missing_target.as_deref())
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        // Populate telemetry regardless of whether override is active,
        // so consumers can see cleared state after clear_override().
        // Why: unwrap_or(0.0) for unset setpoints — the actual override
        // state is tracked by Option<f64> fields on OverrideState. Telemetry
        // is a display layer; consumers needing to distinguish "0.0°C
        // override" from "no override" should read override_state() directly.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.heating_setpoint_c,
            "heating_setpoint_c",
            self.override_state.heating_setpoint_c.unwrap_or(0.0),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.cooling_setpoint_c,
            "cooling_setpoint_c",
            self.override_state.cooling_setpoint_c.unwrap_or(0.0),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.deadband_c,
            "deadband_c",
            self.override_state.deadband_c.unwrap_or(0.0),
        );
        // Reset inversion flag each step; set to 1.0 only when rejected below.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.setpoint_inversion_rejected,
            "setpoint_inversion_rejected",
            0.0,
        );

        if !self.override_state.is_active() {
            return;
        }

        // Validate setpoint ordering when both heating and cooling are set.
        // The required separation is the override's own `deadband_c` when it
        // names one, else the configured hysteresis's analytical overlap-free
        // minimum: any non-inverted pair is valid at the default offset, so
        // only a strictly inverted pair (or a named band the pair cannot
        // keep) is rejected.
        if let (Some(heat), Some(cool)) = (
            self.override_state.heating_setpoint_c,
            self.override_state.cooling_setpoint_c,
        ) {
            let setpoints = ThermalSetpoints {
                heating_c: heat,
                cooling_c: cool,
            };
            let min_gap_c = self
                .override_state
                .deadband_c
                .unwrap_or_else(|| self.thermostat.min_setpoint_gap_c());
            if setpoints.validate_for_deadband(min_gap_c).is_err() {
                // The override violates the deadband: the actor is marked
                // unhealthy (the step fails at the post-decide health check
                // with a typed error) and the emission is rejected with the
                // `setpoint_inversion_rejected` telemetry flag so the
                // rejection is auditable.
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_cache.setpoint_inversion_rejected,
                    "setpoint_inversion_rejected",
                    1.0,
                );
                self.override_violation = Some(format!(
                    "setpoint deadband violation in IdealThermostat '{}': \
                     heating={heat}°C, cooling={cool}°C, gap={gap:.2}°C < required {min_gap_c:.2}°C",
                    self.name,
                    gap = cool - heat,
                ));
                return;
            }
        }

        let signal = self.override_state.signal();
        if let Err(err) = signal.validate_numeric_bounds() {
            self.override_violation = Some(format!(
                "invalid override in IdealThermostat '{}': {err}",
                self.name
            ));
            return;
        }

        tracing::debug!(
            actor = %self.name,
            target = self.target_name(),
            heating_c = ?self.override_state.heating_setpoint_c,
            cooling_c = ?self.override_state.cooling_setpoint_c,
            deadband_c = ?self.override_state.deadband_c,
            "dispatching thermal setpoint override",
        );

        // `UserOverride` tier — matches the central
        // `From<&ControlSignal> for PriorityTier` mapping for
        // `ThermalSetpoint`. The thermostat override is a deliberate
        // user action (hold mode, away setback, DR pre-conditioning)
        // and must take precedence over schedule-level setpoints.
        out.push(DispatchRequest {
            target: self.unit.target.clone(),
            signal,
            priority: PriorityTier::UserOverride,
        });
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        postcard::to_allocvec(&self.override_state)
            .map_err(|e| HaresError::Io(format!("IdealThermostat save_state: {e}")))
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), HaresError> {
        if data.is_empty() {
            return Ok(());
        }
        self.override_state = postcard::from_bytes(data)
            .map_err(|e| HaresError::Io(format!("IdealThermostat load_state: {e}")))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hares_types::ControlSignal;

    use super::*;
    use crate::actor::testing::{assert_target_by_name, test_env};

    #[test]
    fn override_state_is_active_when_any_set() {
        let mut state = OverrideState::none();
        assert!(!state.is_active());

        state.heating_setpoint_c = Some(20.0);
        assert!(state.is_active());

        state.clear();
        assert!(!state.is_active());

        state.cooling_setpoint_c = Some(24.0);
        assert!(state.is_active());

        state.clear();
        assert!(!state.is_active());

        state.deadband_c = Some(1.0);
        assert!(state.is_active());
    }

    #[test]
    fn override_state_heating_factory() {
        let state = OverrideState::heating(20.0);
        assert_eq!(state.heating_setpoint_c, Some(20.0));
        assert_eq!(state.cooling_setpoint_c, None);
        assert_eq!(state.deadband_c, None);
        assert!(state.is_active());
    }

    #[test]
    fn override_state_cooling_factory() {
        let state = OverrideState::cooling(24.0);
        assert_eq!(state.heating_setpoint_c, None);
        assert_eq!(state.cooling_setpoint_c, Some(24.0));
        assert_eq!(state.deadband_c, None);
        assert!(state.is_active());
    }

    #[test]
    fn override_state_dual_factory() {
        let state = OverrideState::dual(20.0, 24.0);
        assert_eq!(state.heating_setpoint_c, Some(20.0));
        assert_eq!(state.cooling_setpoint_c, Some(24.0));
        assert_eq!(state.deadband_c, None);
        assert!(state.is_active());
    }

    #[test]
    fn override_state_with_deadband() {
        let state = OverrideState::heating(20.0).with_deadband(1.0);
        assert_eq!(state.heating_setpoint_c, Some(20.0));
        assert_eq!(state.deadband_c, Some(1.0));
    }

    #[test]
    fn ideal_thermostat_name() {
        let thermostat = IdealThermostat::new("HVAC");
        assert_eq!(thermostat.name(), "IdealThermostat(HVAC)");
    }

    #[test]
    fn ideal_thermostat_no_override_emits_nothing() {
        let mut thermostat = IdealThermostat::new("HVAC");
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert!(requests.is_empty());
    }

    #[test]
    fn ideal_thermostat_heating_override_emits_signal() {
        let mut thermostat = IdealThermostat::new("HVAC").with_heating_setpoint(20.0);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        let req = &requests[0];
        assert_target_by_name(&requests, "HVAC");
        assert_eq!(req.priority, PriorityTier::UserOverride);

        match &req.signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                assert_eq!(*heating_setpoint_c, Some(20.0));
                assert_eq!(*cooling_setpoint_c, None);
                assert_eq!(*deadband_c, None);
            }
            _ => panic!("expected ThermalSetpoint signal"),
        }
    }

    #[test]
    fn ideal_thermostat_cooling_override_emits_signal() {
        let mut thermostat = IdealThermostat::new("HVAC").with_cooling_setpoint(24.0);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        match &requests[0].signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                ..
            } => {
                assert_eq!(*heating_setpoint_c, None);
                assert_eq!(*cooling_setpoint_c, Some(24.0));
            }
            _ => panic!("expected ThermalSetpoint signal"),
        }
    }

    #[test]
    fn ideal_thermostat_dual_override_emits_signal() {
        let mut thermostat = IdealThermostat::new("HVAC").with_setpoints(20.0, 24.0);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        match &requests[0].signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                ..
            } => {
                assert_eq!(*heating_setpoint_c, Some(20.0));
                assert_eq!(*cooling_setpoint_c, Some(24.0));
            }
            _ => panic!("expected ThermalSetpoint signal"),
        }
    }

    #[test]
    fn ideal_thermostat_deadband_override_included() {
        let mut thermostat = IdealThermostat::new("HVAC")
            .with_heating_setpoint(20.0)
            .with_deadband(1.5);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        match &requests[0].signal {
            ControlSignal::ThermalSetpoint { deadband_c, .. } => {
                assert_eq!(*deadband_c, Some(1.5));
            }
            _ => panic!("expected ThermalSetpoint signal"),
        }
    }

    #[test]
    fn a_deadband_override_without_a_setpoint_is_rejected_not_dropped() {
        let mut thermostat =
            IdealThermostat::new("HVAC").with_override(OverrideState::none().with_deadband(1.5));
        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert!(requests.is_empty(), "nothing may be emitted: {requests:?}");
        assert!(!thermostat.healthy(), "the rejection must fail the step");

        let mut thermostat = IdealThermostat::new("HVAC");
        thermostat
            .set_override(OverrideState::none().with_deadband(1.5))
            .expect_err("a deadband needs a named setpoint");
        assert!(!thermostat.has_override());
    }

    #[test]
    fn ideal_thermostat_clear_override_stops_emission() {
        let mut thermostat = IdealThermostat::new("HVAC").with_heating_setpoint(20.0);
        let env = test_env().build();

        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        thermostat.clear_override();
        requests.clear();
        thermostat.decide(&env, &mut requests);
        assert!(requests.is_empty());
    }

    #[test]
    fn ideal_thermostat_set_override_updates_state() {
        let mut thermostat = IdealThermostat::new("HVAC");
        assert!(!thermostat.has_override());

        thermostat
            .set_override(OverrideState::dual(18.0, 26.0))
            .unwrap();
        assert!(thermostat.has_override());

        let state = thermostat.override_state();
        assert_eq!(state.heating_setpoint_c, Some(18.0));
        assert_eq!(state.cooling_setpoint_c, Some(26.0));
    }

    #[test]
    fn ideal_thermostat_uses_user_override_priority() {
        let mut thermostat = IdealThermostat::new("HVAC").with_heating_setpoint(20.0);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests[0].priority, PriorityTier::UserOverride);
    }

    #[test]
    fn ideal_thermostat_target_name_accessible() {
        let thermostat = IdealThermostat::new("MainHVAC");
        assert_eq!(thermostat.target_name(), "MainHVAC");
    }

    #[test]
    fn ideal_thermostat_with_override_state() {
        let state = OverrideState::dual(19.0, 25.0).with_deadband(2.0);
        let mut thermostat = IdealThermostat::new("HVAC").with_override(state);
        let env = test_env().build();
        let mut requests = Vec::new();

        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        match &requests[0].signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                assert_eq!(*heating_setpoint_c, Some(19.0));
                assert_eq!(*cooling_setpoint_c, Some(25.0));
                assert_eq!(*deadband_c, Some(2.0));
            }
            _ => panic!("expected ThermalSetpoint signal"),
        }
    }

    #[test]
    fn set_override_rejects_inverted_state_and_stores_nothing() {
        let mut thermostat = IdealThermostat::new("HVAC");
        // set_override() rejects inverted setpoints with a typed error in
        // every build; the invalid state must not be stored and subsequently
        // emitted.
        let err = thermostat
            .set_override(OverrideState {
                heating_setpoint_c: Some(30.0),
                cooling_setpoint_c: Some(25.0),
                deadband_c: None,
            })
            .expect_err("inverted setpoints must be rejected");
        assert!(err.to_string().contains("setpoint inversion"), "got: {err}");

        // The override must not persist: the error returned before assignment.
        assert!(!thermostat.has_override());

        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert!(requests.is_empty());
    }

    #[test]
    #[should_panic(expected = "heating setpoint (30°C) must not exceed cooling setpoint (25°C)")]
    fn dual_inverted_setpoints_panics() {
        let _ = OverrideState::dual(30.0, 25.0);
    }

    #[test]
    #[should_panic(expected = "heating setpoint (30°C) must not exceed cooling setpoint (25°C)")]
    fn with_setpoints_inverted_panics() {
        let _ = IdealThermostat::new("HVAC").with_setpoints(30.0, 25.0);
    }

    #[test]
    fn set_override_rejects_inverted_state_and_retains_prior() {
        let mut thermostat = IdealThermostat::new("HVAC");

        // Set a valid override first.
        thermostat
            .set_override(OverrideState::dual(20.0, 26.0))
            .unwrap();
        assert!(thermostat.has_override());
        assert_eq!(thermostat.override_state().heating_setpoint_c, Some(20.0));
        assert_eq!(thermostat.override_state().cooling_setpoint_c, Some(26.0));

        // Try to set an inverted override: rejected with a typed error.
        let _ = thermostat.set_override(OverrideState {
            heating_setpoint_c: Some(30.0),
            cooling_setpoint_c: Some(25.0),
            deadband_c: None,
        });

        // The prior valid state must be retained.
        assert!(thermostat.has_override());
        assert_eq!(thermostat.override_state().heating_setpoint_c, Some(20.0));
        assert_eq!(thermostat.override_state().cooling_setpoint_c, Some(26.0));
    }

    #[test]
    fn decide_rejects_deadband_violation_and_marks_unhealthy() {
        let mut thermostat = IdealThermostat::new("HVAC").with_deadband_offset(0.75);
        // Offset 0.75 requires a 0.5 C separation. These setpoints (20.0,
        // 20.3) are not inverted but violate the required gap. set_override()
        // accepts them (heating < cooling passes the basic check), but
        // decide() must reject emission and mark the actor unhealthy (the
        // step fails at the post-decide health check).
        thermostat
            .set_override(OverrideState {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(20.3),
                deadband_c: None,
            })
            .expect("not inverted, so set_override accepts");
        assert!(thermostat.has_override());
        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert!(requests.is_empty());
        assert!(
            !thermostat.healthy(),
            "a deadband-violating override must mark the actor unhealthy"
        );
        let telemetry = thermostat.telemetry().unwrap();
        assert_eq!(telemetry.get("setpoint_inversion_rejected"), Some(1.0));
    }

    #[test]
    fn decide_honours_an_explicit_override_deadband() {
        // `with_override` bypasses `set_override`'s signal validator, so the
        // pair reaches `decide` for the actor's own check.
        let mut thermostat = IdealThermostat::new("HVAC").with_override(OverrideState {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(21.0),
            deadband_c: Some(2.0),
        });
        // The override's own deadband is the required separation: a 1 C gap
        // is below the 2 C band and is rejected even though the configured
        // minimum separation is zero at the default offset.
        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "the 1 C gap is below the 2 C override band"
        );
        assert!(!thermostat.healthy());
    }

    #[test]
    fn equal_setpoints_are_accepted_at_the_default_zero_minimum_gap() {
        let mut thermostat = IdealThermostat::new("HVAC");
        thermostat
            .set_override(OverrideState::dual(20.0, 20.0))
            .expect("equal setpoints are not inverted");

        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);
        assert!(thermostat.healthy());
    }

    #[test]
    fn a_default_offset_accepts_a_tight_non_inverted_pair() {
        let mut thermostat = IdealThermostat::new("HVAC");
        // The default 0.2 offset requires no separation: a 0.5 C gap is a
        // valid non-inverted pair the ideal controller holds.
        thermostat
            .set_override(OverrideState::dual(20.0, 20.5))
            .unwrap();
        let env = test_env().build();
        let mut requests = Vec::new();
        thermostat.decide(&env, &mut requests);
        assert_eq!(
            requests.len(),
            1,
            "the default offset requires no separation"
        );
        assert!(thermostat.healthy());
    }

    #[test]
    fn save_state_load_state_round_trip_override_preserved() {
        let mut thermostat = IdealThermostat::new("HVAC");
        thermostat
            .set_override(OverrideState::heating(20.0))
            .unwrap();

        let blob = thermostat.save_state().expect("save_state should succeed");
        assert!(
            !blob.is_empty(),
            "stateful actor must produce non-empty blob"
        );

        let mut restored = IdealThermostat::new("HVAC");
        assert!(
            !restored.has_override(),
            "default thermostat should not have override"
        );

        restored
            .load_state(&blob)
            .expect("load_state should succeed");
        assert!(
            restored.has_override(),
            "override must be preserved after load_state"
        );

        let state = restored.override_state();
        assert_eq!(state.heating_setpoint_c, Some(20.0));
    }
}
