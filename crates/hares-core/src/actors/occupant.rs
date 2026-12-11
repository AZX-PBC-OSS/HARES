//! Occupant actor -- behavioral control over equipment based on presence.
//!
//! The Occupant actor models *external human behavior* that acts on equipment from outside:
//! - Turning lights off when leaving the room (override equipment's default schedule)
//! - Starting a washing machine cycle (trigger an event on the appliance)
//! - Plugging/unplugging an EV (connect/disconnect)
//! - Changing EV charge mode (eco/fast)
//!
//! Equipment is self-contained with internal schedules. The occupant only pushes
//! control signals -- never mutates environment or equipment state directly.
//!
//! # Example
//!
//! ```ignore
//! use hares_core::actors::Occupant;
//! use hares_core::Actor;
//!
//! // Create an occupant with home/away schedule
//! let mut occupant = Occupant::new("Resident1")
//!     .with_lighting_target("Indoor Lighting")
//!     .with_ev_target("EV")
//!     .with_presence_schedule(presence_array);
//!
//! // In the dwelling loop, the actor will dispatch signals based on presence
//! let mut requests = Vec::new();
//! occupant.decide(&env, &mut requests);
//! ```

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_types::{
    ControlCapabilities, ControlSignal, EndUse, EnvironmentState, EvConnectionState, HaresError,
    OperatingMode, Telemetry, TelemetryField, TelemetrySlotCache,
};

use crate::{Actor, ActorTarget};

/// Occupant presence state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Presence {
    /// Occupant is home and active.
    #[default]
    Home,
    /// Occupant is away from home.
    Away,
    /// Occupant is home but sleeping.
    Sleeping,
}

impl Presence {
    /// Returns true if occupant is present (home or sleeping).
    pub fn is_present(&self) -> bool {
        matches!(self, Presence::Home | Presence::Sleeping)
    }

    /// Returns true if occupant is away.
    pub fn is_away(&self) -> bool {
        matches!(self, Presence::Away)
    }
}

/// Configuration for equipment control behavior.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EquipmentBehavior {
    /// Turn off equipment when away.
    pub off_when_away: bool,
    /// Turn on equipment when returning home.
    pub on_when_home: bool,
    /// Override power setpoint when equipment is active.
    pub power_setpoint_w: Option<f64>,
    /// Apply load fraction when equipment is active.
    pub load_fraction: Option<f64>,
}

impl EquipmentBehavior {
    /// Creates default behavior with no overrides.
    pub fn none() -> Self {
        Self::default()
    }

    /// Turn off equipment when away.
    pub fn off_when_away(mut self) -> Self {
        self.off_when_away = true;
        self
    }

    /// Turn on equipment when home.
    pub fn on_when_home(mut self) -> Self {
        self.on_when_home = true;
        self
    }

    /// Set power setpoint for equipment.
    ///
    /// # Panics (debug only)
    ///
    /// Panics if `w` is negative.
    pub fn with_power_setpoint(mut self, w: f64) -> Self {
        debug_assert!(w >= 0.0, "power setpoint must be non-negative, got {w}");
        self.power_setpoint_w = Some(w);
        self
    }

    /// Set load fraction for equipment.
    ///
    /// # Panics (debug only)
    ///
    /// Panics if `fraction` is outside `[0.0, 1.0]`.
    pub fn with_load_fraction(mut self, fraction: f64) -> Self {
        debug_assert!(
            (0.0..=1.0).contains(&fraction),
            "load fraction must be in [0.0, 1.0], got {fraction}"
        );
        self.load_fraction = Some(fraction);
        self
    }
}

/// Actor that models occupant behavior and dispatches control signals to equipment.
///
/// The occupant acts on equipment based on their presence state (home/away/sleeping)
/// and configured behavioral preferences. All control flows through the dispatch
/// pipeline -- the occupant never directly mutates equipment state.
pub struct Occupant {
    /// Actor name for diagnostics.
    name: Arc<str>,
    /// Pre-computed presence schedule (one entry per timestep).
    presence_schedule: Vec<Presence>,
    /// Current timestep index into presence_schedule.
    current_step: usize,
    /// Previous presence state for transition detection.
    previous_presence: Presence,
    /// Pre-cached dispatch target + behavior for lighting.
    lighting: Option<(DispatchTarget, EquipmentBehavior)>,
    /// Pre-cached dispatch target + behavior for appliances.
    appliance: Option<(DispatchTarget, EquipmentBehavior)>,
    /// Pre-cached dispatch target + behavior for EV.
    ev: Option<(DispatchTarget, EquipmentBehavior)>,
    /// Pre-cached dispatch target + behavior for plug loads.
    plug_loads: Option<(DispatchTarget, EquipmentBehavior)>,
    /// Whether `with_presence_schedule()` was explicitly called.
    /// `false` + configured equipment targets = unwired schedule (dead code).
    schedule_configured: bool,
    /// Every configured target with the capabilities its behavior sends.
    targets: Vec<ActorTarget>,
    /// Cumulative count of presence transitions observed over the simulation.
    presence_change_count: f64,
    /// Actor telemetry: observable decision state for diagnostics.
    telemetry: Telemetry,
    /// Per-channel slot caches for the hot-loop telemetry writes, so a
    /// steady-state `decide` resolves each dense slot without hashing its key.
    telemetry_cache: OccupantTelemetryCache,
}

/// Per-channel slot caches for [`Occupant`]'s hot-loop telemetry writes; a
/// schema-generation mismatch refreshes a cache in place.
#[derive(Debug, Default)]
struct OccupantTelemetryCache {
    away: TelemetrySlotCache,
    transition: TelemetrySlotCache,
    signals_count: TelemetrySlotCache,
    current_step: TelemetrySlotCache,
    presence_changes: TelemetrySlotCache,
}

impl Occupant {
    /// The declared telemetry: presence state, the step's dispatch count,
    /// the running presence-change total and the step index.
    pub const OUTPUT_VARIABLES: &'static [TelemetryField] = &[
        TelemetryField::state_flag("away", "1 when the occupant's current presence is Away"),
        TelemetryField::state_flag(
            "transition",
            "1 on the step the occupant's presence changed",
        ),
        TelemetryField::step_count("signals_count", "Dispatch requests emitted this step"),
        TelemetryField::running_total(
            "presence_changes",
            hares_types::Unit::Count,
            "Cumulative presence changes since init",
        ),
        TelemetryField::running_total(
            "current_step",
            hares_types::Unit::Count,
            "The step index the actor last decided at",
        ),
    ];

    /// Creates a new Occupant actor with the given name.
    pub fn new(name: &str) -> Self {
        let telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
        Self {
            name: Arc::from(name),
            presence_schedule: vec![Presence::Home],
            current_step: 0,
            previous_presence: Presence::Home,
            lighting: None,
            appliance: None,
            ev: None,
            plug_loads: None,
            schedule_configured: false,
            targets: Vec::new(),
            presence_change_count: 0.0,
            telemetry,
            telemetry_cache: OccupantTelemetryCache::default(),
        }
    }

    /// Sets the presence schedule for the occupant.
    ///
    /// The schedule is a pre-computed array of presence states, one per timestep.
    /// This avoids per-step computation and enables deterministic behavior.
    pub fn with_presence_schedule(mut self, schedule: Vec<Presence>) -> Self {
        self.schedule_configured = true;
        self.presence_schedule = schedule;
        self
    }

    /// Configures lighting equipment target and behavior.
    pub fn with_lighting(mut self, target_name: &str, behavior: EquipmentBehavior) -> Self {
        self.lighting = Some((DispatchTarget::ByName(target_name.into()), behavior));
        self.declare_targets()
    }

    /// Configures appliance equipment target and behavior.
    pub fn with_appliance(mut self, target_name: &str, behavior: EquipmentBehavior) -> Self {
        self.appliance = Some((DispatchTarget::ByName(target_name.into()), behavior));
        self.declare_targets()
    }

    /// Configures EV equipment target and behavior.
    pub fn with_ev(mut self, target_name: &str, behavior: EquipmentBehavior) -> Self {
        self.ev = Some((DispatchTarget::ByName(target_name.into()), behavior));
        self.declare_targets()
    }

    /// Configures plug loads by end-use category.
    pub fn with_plug_loads(mut self, end_use: EndUse, behavior: EquipmentBehavior) -> Self {
        self.plug_loads = Some((DispatchTarget::ByEndUse(end_use), behavior));
        self.declare_targets()
    }

    /// Rebuilds [`Actor::dispatch_targets`] from the configured targets:
    /// an EV is plugged and unplugged, any other target switched by mode,
    /// and each takes the power setpoint or load fraction it is given.
    fn declare_targets(mut self) -> Self {
        let required = |behavior: &EquipmentBehavior, is_ev: bool| {
            let mut required = ControlCapabilities::empty();
            if behavior.off_when_away || behavior.on_when_home {
                required |= if is_ev {
                    ControlCapabilities::EV_PLUG_IN
                } else {
                    ControlCapabilities::MODE_OVERRIDE
                };
            }
            if behavior.power_setpoint_w.is_some() {
                required |= ControlCapabilities::POWER_SETPOINT;
            }
            if behavior.load_fraction.is_some() && !is_ev {
                required |= ControlCapabilities::LOAD_FRACTION;
            }
            required
        };
        self.targets = [
            (&self.lighting, false),
            (&self.appliance, false),
            (&self.ev, true),
            (&self.plug_loads, false),
        ]
        .into_iter()
        .filter_map(|(configured, is_ev)| {
            configured.as_ref().map(|(target, behavior)| ActorTarget {
                target: target.clone(),
                required: required(behavior, is_ev),
            })
        })
        .collect();
        self
    }

    /// Returns the current presence state, read at the actor's own step
    /// counter.
    ///
    /// The clock path is `presence_at`: `decide` reads
    /// presence at the environment's schedule row. This counter read is
    /// the fallback for states built without an environment manager.
    ///
    /// # Panics (debug only)
    ///
    /// Panics if `current_step` exceeds the schedule length -- the schedule
    /// must cover the full simulation duration.
    pub fn current_presence(&self) -> Presence {
        self.presence_at(self.current_step)
    }

    /// The presence at one schedule position.
    ///
    /// # Panics (debug only)
    ///
    /// Panics if `index` exceeds the schedule length -- the schedule must
    /// cover the full simulation (the calendar's rows).
    fn presence_at(&self, index: usize) -> Presence {
        debug_assert!(
            index < self.presence_schedule.len(),
            "presence schedule exhausted at step {index} (schedule length {})",
            self.presence_schedule.len(),
        );
        self.presence_schedule
            .get(index)
            .copied()
            .unwrap_or(Presence::Home)
    }

    /// The presence position this step reads: the environment's calendar
    /// schedule row when the state carries one (the same row addressing
    /// the occupancy column's values, so presence follows the clock
    /// whatever ran before production - warm-up days, a checkpoint
    /// restore), else the actor's own step counter.
    fn presence_index(&self, env: &EnvironmentState) -> usize {
        env.schedule_row.unwrap_or(self.current_step)
    }

    /// Returns true if the occupant is currently present.
    pub fn is_present(&self) -> bool {
        self.current_presence().is_present()
    }

    /// Advances the timestep counter.
    ///
    /// Called automatically by `decide()` -- no need to call manually.
    fn advance_step(&mut self, presence: Presence) {
        self.previous_presence = presence;
        self.current_step = self.current_step.saturating_add(1);
        #[cfg(debug_assertions)]
        {
            let has_targets = self.lighting.is_some()
                || self.appliance.is_some()
                || self.ev.is_some()
                || self.plug_loads.is_some();
            debug_assert!(
                !has_targets || self.schedule_configured,
                "occupant '{}' has equipment targets configured but with_presence_schedule() was never called; \
                 behavioral control logic is dead code",
                self.name,
            );
        }
    }

    /// Generates control signals for equipment based on behavior and presence.
    ///
    /// Mode signals (`off_when_away`, `on_when_home`) are event-driven -- they fire
    /// on transitions or while the triggering condition holds (away → Off each step).
    /// Continuous controls (`power_setpoint_w`, `load_fraction`) are re-sent every
    /// step while present, keeping the equipment override active for the duration.
    fn dispatch_for_behavior(
        target: &DispatchTarget,
        behavior: &EquipmentBehavior,
        presence: Presence,
        is_transition: bool,
        out: &mut Vec<DispatchRequest>,
    ) {
        let has_continuous_control =
            behavior.load_fraction.is_some() || behavior.power_setpoint_w.is_some();
        let has_mode_control = behavior.off_when_away || behavior.on_when_home;
        if !is_transition && !has_mode_control && !has_continuous_control {
            return;
        }

        // Handle away mode: turn off equipment.
        // Uses `UserOverride` — the occupant explicitly commanding equipment
        // to turn off is a deliberate user action, not a schedule event.
        if presence.is_away() && behavior.off_when_away {
            out.push(DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                },
                priority: PriorityTier::UserOverride,
            });
            return;
        }

        // Handle returning home: turn on equipment if configured.
        // Uses `UserOverride` — matches the central mapping for `ModeOverride`.
        if presence.is_present() && is_transition && behavior.on_when_home {
            out.push(DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::ModeOverride {
                    mode: OperatingMode::Standby,
                },
                priority: PriorityTier::UserOverride,
            });
        }

        if presence.is_present() {
            push_power_setpoint_if(target, behavior, out);
            push_load_fraction_if(target, behavior, out);
        }
    }

    /// Generates EV-specific control signals.
    ///
    /// EV mode changes (plug/unplug) are transition-only -- dispatched once when
    /// presence changes, not every step. Non-EV equipment re-sends `Off` each step
    /// while away (idempotent) because the equipment has no "plugged in" concept.
    fn dispatch_for_ev(
        target: &DispatchTarget,
        behavior: &EquipmentBehavior,
        presence: Presence,
        is_transition: bool,
        out: &mut Vec<DispatchRequest>,
    ) {
        if is_transition {
            if presence.is_present() && behavior.on_when_home {
                // `Schedule` tier — the occupant's presence schedule triggers
                // a normal operational state change, not a user override.
                out.push(DispatchRequest {
                    target: target.clone(),
                    signal: ControlSignal::EvPlugIn {
                        state: EvConnectionState::HomePluggedIn,
                    },
                    priority: PriorityTier::Schedule,
                });
            } else if presence.is_away() && behavior.off_when_away {
                // `Schedule` tier — matches the central mapping for `EvPlugIn`.
                out.push(DispatchRequest {
                    target: target.clone(),
                    signal: ControlSignal::EvPlugIn {
                        state: EvConnectionState::Disconnected,
                    },
                    priority: PriorityTier::Schedule,
                });
            }
        }

        // EV power limit (charge rate control) -- only when plugged in
        if presence.is_present() {
            push_power_setpoint_if(target, behavior, out);
        }
    }
}

/// Pushes a `PowerSetpoint` if the behavior has one configured.
///
/// Uses `UserOverride` rather than the central mapping's `Schedule` default:
/// the occupant explicitly setting a power target is a deliberate user action,
/// not a scheduled operating point.
fn push_power_setpoint_if(
    target: &DispatchTarget,
    behavior: &EquipmentBehavior,
    out: &mut Vec<DispatchRequest>,
) {
    if let Some(power_w) = behavior.power_setpoint_w {
        out.push(DispatchRequest {
            target: target.clone(),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::UserOverride,
        });
    }
}

/// Pushes a `LoadFraction` if the behavior has one configured.
///
/// Uses `UserOverride` rather than the central mapping's `Schedule` default:
/// the occupant explicitly limiting equipment load is a deliberate user action,
/// not a scheduled operating point.
fn push_load_fraction_if(
    target: &DispatchTarget,
    behavior: &EquipmentBehavior,
    out: &mut Vec<DispatchRequest>,
) {
    if let Some(fraction) = behavior.load_fraction {
        out.push(DispatchRequest {
            target: target.clone(),
            signal: ControlSignal::LoadFraction { fraction },
            priority: PriorityTier::UserOverride,
        });
    }
}

fn presence_as_f64(p: Presence) -> f64 {
    match p {
        Presence::Home => 0.0,
        Presence::Away => 1.0,
        Presence::Sleeping => 2.0,
    }
}

/// Serializable snapshot of Occupant mutable runtime state for checkpointing.
#[derive(Serialize, Deserialize)]
struct OccupantSnapshot {
    current_step: usize,
    previous_presence: Presence,
    presence_change_count: f64,
}

impl Actor for Occupant {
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
        &self.targets
    }

    fn decide(&mut self, env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        let presence_index = self.presence_index(env);
        let current_presence = self.presence_at(presence_index);
        let is_transition = current_presence != self.previous_presence;

        let before = out.len();

        if let Some((target, behavior)) = &self.lighting {
            Self::dispatch_for_behavior(target, behavior, current_presence, is_transition, out);
        }

        if let Some((target, behavior)) = &self.appliance {
            Self::dispatch_for_behavior(target, behavior, current_presence, is_transition, out);
        }

        if let Some((target, behavior)) = &self.ev {
            Self::dispatch_for_ev(target, behavior, current_presence, is_transition, out);
        }

        if let Some((target, behavior)) = &self.plug_loads {
            Self::dispatch_for_behavior(target, behavior, current_presence, is_transition, out);
        }

        let dispatched = out.len() - before;

        // Populate telemetry channels for structured observability.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.away,
            "away",
            presence_as_f64(current_presence),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.transition,
            "transition",
            if is_transition { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.signals_count,
            "signals_count",
            dispatched as f64,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.current_step,
            "current_step",
            self.current_step as f64,
        );
        if is_transition {
            self.presence_change_count += 1.0;
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_cache.presence_changes,
            "presence_changes",
            self.presence_change_count,
        );

        if dispatched > 0 || is_transition {
            tracing::debug!(
                actor = %self.name,
                presence = ?current_presence,
                transition = is_transition,
                signals = dispatched,
                "occupant decision",
            );
        }

        self.advance_step(current_presence);
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        let snap = OccupantSnapshot {
            current_step: self.current_step,
            previous_presence: self.previous_presence,
            presence_change_count: self.presence_change_count,
        };
        postcard::to_allocvec(&snap)
            .map_err(|e| HaresError::Io(format!("Occupant save_state: {e}")))
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), HaresError> {
        if data.is_empty() {
            return Ok(());
        }
        let snap: OccupantSnapshot = postcard::from_bytes(data)
            .map_err(|e| HaresError::Io(format!("Occupant load_state: {e}")))?;
        self.current_step = snap.current_step;
        self.previous_presence = snap.previous_presence;
        self.presence_change_count = snap.presence_change_count;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hares_control::{DispatchTarget, PriorityTier};
    use hares_types::{ControlSignal, EndUse, EvConnectionState, OperatingMode};

    use super::{EquipmentBehavior, Occupant, Presence};
    use crate::Actor;
    use crate::actor::testing::test_env;

    #[test]
    fn presence_default_is_home() {
        assert_eq!(Presence::default(), Presence::Home);
        assert!(Presence::Home.is_present());
        assert!(!Presence::Away.is_present());
        assert!(Presence::Sleeping.is_present());
    }

    #[test]
    fn presence_is_away() {
        assert!(Presence::Away.is_away());
        assert!(!Presence::Home.is_away());
        assert!(!Presence::Sleeping.is_away());
    }

    #[test]
    fn equipment_behavior_default_is_none() {
        let behavior = EquipmentBehavior::none();
        assert!(!behavior.off_when_away);
        assert!(!behavior.on_when_home);
        assert_eq!(behavior.power_setpoint_w, None);
        assert_eq!(behavior.load_fraction, None);
    }

    #[test]
    fn equipment_behavior_builder_methods() {
        let behavior = EquipmentBehavior::none()
            .off_when_away()
            .on_when_home()
            .with_power_setpoint(5000.0)
            .with_load_fraction(0.8);

        assert!(behavior.off_when_away);
        assert!(behavior.on_when_home);
        assert_eq!(behavior.power_setpoint_w, Some(5000.0));
        assert_eq!(behavior.load_fraction, Some(0.8));
    }

    #[test]
    fn occupant_name_returns_expected_value() {
        let occupant = Occupant::new("TestOccupant");
        assert_eq!(occupant.name(), "TestOccupant");
    }

    #[test]
    fn occupant_default_presence_is_home() {
        let occupant = Occupant::new("Test");
        assert_eq!(occupant.current_presence(), Presence::Home);
        assert!(occupant.is_present());
    }

    #[test]
    fn occupant_presence_schedule_works() {
        let schedule = vec![Presence::Home, Presence::Away, Presence::Home];
        let mut occupant = Occupant::new("Test").with_presence_schedule(schedule);
        let env = test_env().build();
        let mut requests = Vec::new();

        // Step 0: Home -- after decide, step advances to 1
        assert_eq!(occupant.current_presence(), Presence::Home);
        occupant.decide(&env, &mut requests);
        assert_eq!(occupant.current_presence(), Presence::Away);

        // Step 1: Away -- after decide, step advances to 2
        requests.clear();
        occupant.decide(&env, &mut requests);
        assert_eq!(occupant.current_presence(), Presence::Home);

        // Step 2: Home -- final step
        requests.clear();
        occupant.decide(&env, &mut requests);
    }

    #[test]
    fn occupant_no_targets_emits_nothing() {
        let mut occupant = Occupant::new("Test");
        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);
        assert!(requests.is_empty());
    }

    /// Presence reads the environment's calendar schedule row, not the
    /// actor's own step count: a counter rotated by whatever decided
    /// before production (a warm-up day count's worth of decides, a
    /// checkpoint restore) cannot rotate presence when the environment
    /// names the row the step's calendar date reads. A state without a
    /// schedule row falls back to the counter.
    #[test]
    fn presence_follows_the_environment_schedule_row_not_the_step_counter() {
        // The calendar's presence: row 0 Away, row 1 Home, row 2 Away.
        let schedule = vec![Presence::Away, Presence::Home, Presence::Away];
        let mut occupant = Occupant::new("Test").with_presence_schedule(schedule);
        // A warm-up day's worth of decides rotates the private counter
        // past the schedule's end - the rotation the clock read replaces.
        for _ in 0..10 {
            occupant.advance_step(Presence::Home);
        }
        assert_eq!(occupant.current_step, 10);

        let mut env = test_env().build();
        let mut requests = Vec::new();
        env.schedule_row = Some(1);
        occupant.decide(&env, &mut requests);
        assert_eq!(
            occupant.telemetry.get("away"),
            Some(0.0),
            "the step's presence is row 1's Home, not the rotated counter's exhausted read"
        );

        let mut requests = Vec::new();
        env.schedule_row = Some(0);
        occupant.decide(&env, &mut requests);
        assert_eq!(
            occupant.telemetry.get("away"),
            Some(1.0),
            "the step's presence is row 0's Away"
        );

        // Without a schedule row the counter (the fallback) reads: a
        // counter within the schedule's length reads its own row, the
        // pre-clock behavior kept for states built without an
        // environment manager.
        let mut requests = Vec::new();
        env.schedule_row = None;
        occupant.current_step = 2;
        occupant.decide(&env, &mut requests);
        assert_eq!(
            occupant.telemetry.get("away"),
            Some(1.0),
            "the fallback reads the counter's own row"
        );
    }

    /// The warm-up boundary's save/restore round trip on the Occupant's
    /// own snapshot: save, perturb, restore, and the state is back on
    /// bits, the next decide reading the restored decision state. The
    /// restore runs at the dwelling's warm-up boundary (the actor states
    /// snapshotted before warm-up, loaded after), a path a test cannot
    /// reach through the dwelling alone, so the pin is here: a snapshot
    /// that loses a field or a restore that drops one fails on bits
    /// independent of the restore's reachability.
    #[test]
    fn occupant_snapshot_round_trips_on_bits() {
        // The schedule moves presence across the driven steps so every
        // snapshot field leaves its construction value: the counter, the
        // previous presence, the transition count.
        let schedule = vec![
            Presence::Home,
            Presence::Away,
            Presence::Home,
            Presence::Away,
        ];
        let mut occupant = Occupant::new("Test").with_presence_schedule(schedule);
        let env = test_env().build();
        let mut requests = Vec::new();

        // Two decides: step 2 read, previous presence Away (the second
        // decide's transition), one presence change counted.
        occupant.decide(&env, &mut requests);
        occupant.decide(&env, &mut requests);
        let saved = occupant.save_state().expect("the snapshot saves");

        // Perturb: a third decide moves every field the snapshot carries.
        occupant.decide(&env, &mut requests);
        let perturbed = occupant.save_state().expect("the snapshot saves");
        assert_ne!(
            saved, perturbed,
            "the perturbation must move the saved state for this round trip to mean anything"
        );

        // Restore, then re-save: the state comes back on bits.
        occupant.load_state(&saved).expect("the snapshot restores");
        let restored = occupant.save_state().expect("the snapshot saves");
        assert_eq!(
            saved, restored,
            "the restore must put the saved state back on bits"
        );

        // The restored decision state is live: the next decide reads the
        // restored counter's row (Home) against the restored previous
        // presence (Away), so the transition fires, the count continues
        // from the restored total, and the step channel reads the
        // restored counter.
        occupant.decide(&env, &mut requests);
        assert_eq!(
            occupant.telemetry.get("transition"),
            Some(1.0),
            "the next decide must see the restored previous presence (Away) against \
             the restored counter's Home: a dropped restore reads no transition"
        );
        assert_eq!(
            occupant.telemetry.get("current_step"),
            Some(2.0),
            "the decide must read the restored counter, not the perturbation's"
        );
        assert_eq!(
            occupant.telemetry.get("presence_changes"),
            Some(2.0),
            "the transition count must continue from the restored total"
        );
    }

    #[test]
    fn occupant_lighting_off_when_away_emits_signal() {
        let schedule = vec![Presence::Away];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Indoor Lights", EquipmentBehavior::none().off_when_away());

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].priority, PriorityTier::UserOverride);
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByName("Indoor Lights".into())
        );
        assert!(
            matches!(
                requests[0].signal,
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Off
                }
            ),
            "expected ModeOverride Off"
        );
    }

    #[test]
    fn occupant_lighting_no_signal_when_home() {
        let schedule = vec![Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Indoor Lights", EquipmentBehavior::none().off_when_away());

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        // When home with off_when_away only, no signal emitted
        assert!(requests.is_empty());
    }

    #[test]
    fn occupant_appliance_on_when_home_emits_signal() {
        let schedule = vec![Presence::Away, Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule.clone())
            .with_appliance("Washer", EquipmentBehavior::none().on_when_home());

        let env = test_env().build();
        let mut requests = Vec::new();

        // Step 0: Away (no signal, no transition)
        occupant.decide(&env, &mut requests);
        assert!(requests.is_empty());

        // Step 1: Home (transition from Away, signal emitted)
        requests.clear();
        occupant.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].priority, PriorityTier::UserOverride);
        assert_eq!(requests[0].target, DispatchTarget::ByName("Washer".into()));
        assert!(
            matches!(
                requests[0].signal,
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Standby
                }
            ),
            "expected ModeOverride Standby"
        );
    }

    #[test]
    fn occupant_ev_plug_unplug_on_transition() {
        let schedule = vec![Presence::Away, Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule.clone())
            .with_ev(
                "MyEV",
                EquipmentBehavior::none().on_when_home().off_when_away(),
            );

        let env = test_env().build();
        let mut requests = Vec::new();

        // Step 0: Away at start (no transition, but off_when_away applies)
        occupant.decide(&env, &mut requests);
        // First step is always transition from default(Home) to first schedule value
        // Actually: default is Home, first step goes to Away -> that's a transition
        assert!(!requests.is_empty());
        let has_unplug = requests.iter().any(|r| {
            matches!(
                r.signal,
                ControlSignal::EvPlugIn {
                    state: EvConnectionState::Disconnected,
                }
            )
        });
        assert!(
            has_unplug,
            "expected EvPlugIn(Disconnected) signal when transitioning to Away"
        );

        // Step 1: Home (plug in)
        requests.clear();
        occupant.decide(&env, &mut requests);

        assert!(!requests.is_empty());
        let has_plug = requests.iter().any(|r| {
            matches!(
                r.signal,
                ControlSignal::EvPlugIn {
                    state: EvConnectionState::HomePluggedIn,
                }
            )
        });
        assert!(
            has_plug,
            "expected EvPlugIn(HomePluggedIn) signal when transitioning to Home"
        );
    }

    #[test]
    fn occupant_ev_power_setpoint_when_home() {
        let schedule = vec![Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_ev(
                "MyEV",
                EquipmentBehavior::none().with_power_setpoint(7200.0),
            );

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        let has_power_setpoint = requests.iter().any(|r| {
            matches!(r.signal, ControlSignal::PowerSetpoint { active_power_w, .. } if (active_power_w - 7200.0).abs() < 0.01)
        });
        assert!(has_power_setpoint, "expected PowerSetpoint signal for EV");
    }

    #[test]
    fn occupant_plug_loads_by_end_use() {
        let schedule = vec![Presence::Away];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_plug_loads(
                EndUse::PLUG_LOADS,
                EquipmentBehavior::none().off_when_away(),
            );

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByEndUse(EndUse::PLUG_LOADS)
        );
        assert!(
            matches!(
                requests[0].signal,
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Off
                }
            ),
            "expected ModeOverride Off for plug loads"
        );
    }

    #[test]
    fn occupant_load_fraction_signal() {
        let schedule = vec![Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Lights", EquipmentBehavior::none().with_load_fraction(0.5));

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        let has_load_fraction = requests.iter().any(|r| {
            matches!(r.signal, ControlSignal::LoadFraction { fraction } if (fraction - 0.5).abs() < 0.01)
        });
        assert!(has_load_fraction, "expected LoadFraction signal");
    }

    #[test]
    fn occupant_uses_user_override_priority() {
        let schedule = vec![Presence::Away];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Lights", EquipmentBehavior::none().off_when_away());

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        assert_eq!(requests[0].priority, PriorityTier::UserOverride);
    }

    #[test]
    fn occupant_multiple_equipment_targets() {
        let schedule = vec![Presence::Away];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Lights", EquipmentBehavior::none().off_when_away())
            .with_appliance("Washer", EquipmentBehavior::none().off_when_away())
            .with_plug_loads(
                EndUse::PLUG_LOADS,
                EquipmentBehavior::none().off_when_away(),
            );

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        // Should emit 3 signals: lights off, appliance off, plug loads off
        assert_eq!(requests.len(), 3);

        let lighting_signal = requests
            .iter()
            .any(|r| matches!(r.target, DispatchTarget::ByName(ref n) if &**n == "Lights"));
        let appliance_signal = requests
            .iter()
            .any(|r| matches!(r.target, DispatchTarget::ByName(ref n) if &**n == "Washer"));
        let plug_loads_signal = requests.iter().any(
            |r| matches!(r.target, DispatchTarget::ByEndUse(ref e) if *e == EndUse::PLUG_LOADS),
        );

        assert!(lighting_signal, "expected lighting signal");
        assert!(appliance_signal, "expected appliance signal");
        assert!(plug_loads_signal, "expected plug loads signal");
    }

    #[test]
    fn occupant_no_duplicate_signals_on_same_presence() {
        // When presence doesn't change, no transition signals should be emitted
        // (unless continuous control like power setpoint is configured)
        let schedule = vec![Presence::Home, Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Lights", EquipmentBehavior::none().on_when_home());

        let env = test_env().build();
        let mut requests = Vec::new();

        // First step: transition from default Home to scheduled Home
        // This is NOT a transition (Home -> Home), so no on_when_home signal
        occupant.decide(&env, &mut requests);
        // Actually: default is Home, first step is index 0 which is Home
        // So we're at Home already, first step stays Home -> no transition
        assert!(requests.is_empty(), "no signal expected when staying home");

        // Second step: Home -> Home (no transition)
        requests.clear();
        occupant.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "no signal expected when staying home (second step)"
        );
    }

    #[test]
    fn occupant_sleeping_is_present() {
        let schedule = vec![Presence::Sleeping];
        let occupant = Occupant::new("Test").with_presence_schedule(schedule);

        assert!(occupant.is_present());
        assert!(!occupant.current_presence().is_away());
    }

    #[test]
    fn occupant_transition_home_to_sleeping_no_signal() {
        // Home -> Sleeping is not an away transition, so off_when_away shouldn't trigger
        let schedule = vec![Presence::Home, Presence::Sleeping];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting("Lights", EquipmentBehavior::none().off_when_away());

        let env = test_env().build();
        let mut requests = Vec::new();

        // Step 0: Home (default is Home, so no transition)
        occupant.decide(&env, &mut requests);
        assert!(requests.is_empty(), "no signal expected when staying home");

        // Step 1: Home -> Sleeping (still present, no off signal)
        requests.clear();
        occupant.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "no off signal when going to sleep (still present)"
        );
    }

    #[test]
    fn lighting_power_setpoint_not_sent_when_away() {
        // Regression: power setpoint must NOT leak to non-EV equipment when away
        let schedule = vec![Presence::Away];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting(
                "Lights",
                EquipmentBehavior::none().with_power_setpoint(1000.0),
            )
            .with_ev("MyEV", EquipmentBehavior::none());

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);

        let has_power_for_lights = requests.iter().any(|r| {
            matches!(&r.target, DispatchTarget::ByName(n) if &**n == "Lights")
                && matches!(r.signal, ControlSignal::PowerSetpoint { .. })
        });
        assert!(
            !has_power_for_lights,
            "lighting must not receive PowerSetpoint when occupant is away"
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "presence schedule exhausted")]
    fn schedule_exhaustion_panics_in_debug() {
        let schedule = vec![Presence::Home];
        let mut occupant = Occupant::new("Test").with_presence_schedule(schedule);
        let env = test_env().build();
        let mut requests = Vec::new();

        // Step 0: consumes the only entry, advances to step 1
        occupant.decide(&env, &mut requests);
        // Step 1: schedule exhausted -- debug_assert fires
        occupant.decide(&env, &mut requests);
    }

    #[test]
    fn continuous_power_setpoint_sent_every_step_while_present() {
        let schedule = vec![Presence::Home, Presence::Home];
        let mut occupant = Occupant::new("Test")
            .with_presence_schedule(schedule)
            .with_lighting(
                "Lights",
                EquipmentBehavior::none().with_power_setpoint(1000.0),
            );

        let env = test_env().build();
        let mut requests = Vec::new();

        occupant.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1, "power setpoint sent on first step");

        requests.clear();
        occupant.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1, "power setpoint re-sent on second step");
    }

    #[test]
    fn save_state_load_state_round_trip_preserves_current_step() {
        let schedule = vec![Presence::Home, Presence::Away, Presence::Home];
        let mut actor = Occupant::new("Test").with_presence_schedule(schedule);
        let env = test_env().build();
        let mut requests = Vec::new();

        // Step through to build state
        actor.decide(&env, &mut requests);
        requests.clear();
        actor.decide(&env, &mut requests);
        requests.clear();

        // current_step should be 2, previous_presence should be Away
        let blob = actor.save_state().expect("save_state should succeed");
        assert!(
            !blob.is_empty(),
            "stateful actor must produce non-empty blob"
        );

        let mut restored = Occupant::new("Test").with_presence_schedule(vec![
            Presence::Home,
            Presence::Away,
            Presence::Home,
        ]);
        restored
            .load_state(&blob)
            .expect("load_state should succeed");

        assert_eq!(restored.current_step, 2, "current_step must be preserved");
        assert_eq!(restored.previous_presence, Presence::Away);
    }

    #[test]
    fn post_restore_current_step_not_reset_to_zero() {
        let schedule = vec![Presence::Home, Presence::Home, Presence::Away];
        let mut actor = Occupant::new("Test").with_presence_schedule(schedule.clone());
        let env = test_env().build();
        let mut requests = Vec::new();

        // Step twice through
        actor.decide(&env, &mut requests);
        requests.clear();
        actor.decide(&env, &mut requests);

        let blob = actor.save_state().expect("save_state should succeed");

        let mut restored = Occupant::new("Test").with_presence_schedule(schedule);
        restored
            .load_state(&blob)
            .expect("load_state should succeed");

        assert_ne!(
            restored.current_step, 0,
            "current_step must not be the default 0 after restore"
        );
    }
}
