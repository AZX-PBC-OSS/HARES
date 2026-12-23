//! Typed first-law state continuity across live equipment replacement.
//!
//! A replacement is fresh by default (`StateTransferPolicy::Fresh`). A caller
//! that opts into `StateTransferPolicy::Preserve` asks the evicted equipment
//! for its typed continuity state and hands it to the initialized replacement
//! before any roster mutation commits. Equipment classes that do not model a
//! continuity contract return `None` from capture and fail closed on apply, so
//! an unsupported preserve request is rejected atomically rather than silently
//! dropping the state.

use hares_types::rng::RngStream;
use hares_types::{EquipmentDescriptor, HaresError, ScheduleSourceState};

pub use crate::battery::BatteryContinuityState;
pub use crate::ev::EvContinuityState;
pub use crate::hvac::HvacContinuityState;

/// How a live equipment replacement initializes the incoming unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StateTransferPolicy {
    /// Initialize the replacement from its configured initial state, ignoring
    /// the evicted unit's runtime state. The default, and the pre-existing
    /// replacement contract.
    #[default]
    Fresh,
    /// Capture the evicted unit's validated first-law continuity state and
    /// apply it to the initialized replacement before roster commit. Fails
    /// closed when either side does not support continuity.
    Preserve,
}

/// The typed continuity state a supported equipment captures for replacement.
///
/// Each variant is owned by one equipment domain and applied only by a
/// replacement that supports the same domain. There is no type-erased payload
/// and no downcasting: an unsupported or cross-domain replacement fails
/// closed with [`HaresError::Equipment`].
#[derive(Clone, Debug, PartialEq)]
pub enum EquipmentContinuityState {
    /// Thermal and draw-schedule continuity for a storage water heater.
    WaterHeater(WaterHeaterContinuityState),
    /// Electrochemical and DER continuity for a stationary battery.
    Battery(BatteryContinuityState),
    /// Electrochemical and DER continuity for an electric vehicle.
    Ev(EvContinuityState),
    /// Thermostat setpoint and schedule continuity for HVAC equipment.
    Hvac(HvacContinuityState),
    /// Cycle-clock, random-stream, and event-schedule continuity for an
    /// event-driven appliance.
    Appliance(ApplianceContinuityState),
}

impl EquipmentContinuityState {
    /// The human-readable equipment domain this state belongs to.
    #[must_use]
    pub fn domain_name(&self) -> &'static str {
        match self {
            Self::WaterHeater(_) => "water heater",
            Self::Battery(_) => "battery",
            Self::Ev(_) => "EV",
            Self::Hvac(_) => "HVAC",
            Self::Appliance(_) => "appliance",
        }
    }
}

/// The validated continuity state of a storage water heater.
///
/// Only the tank's volume-weighted mean temperature and the mutable schedule
/// source positions carry across; the replacement keeps its own configured
/// volume, node count, fuel/technology, setpoint, and siting.
#[derive(Clone, Debug, PartialEq)]
pub struct WaterHeaterContinuityState {
    /// Volume-weighted mean tank temperature at replacement time [°C].
    pub mean_tank_temp_c: f64,
    /// Draw-schedule source position at replacement time, when the donor has
    /// one.
    pub draw_source_state: Option<ScheduleSourceState>,
    /// Mains-temperature schedule source position, when the donor has one.
    pub mains_source_state: Option<ScheduleSourceState>,
    /// Wet-appliance draw schedule source position, when the donor has one.
    pub appliance_draw_source_state: Option<ScheduleSourceState>,
}

/// The fail-closed error for an equipment or state domain pair with no
/// continuity contract, or for a cross-domain `Preserve` request.
pub(crate) fn continuity_mismatch_error(
    descriptor: &EquipmentDescriptor,
    state: &EquipmentContinuityState,
) -> HaresError {
    HaresError::Equipment(format!(
        "equipment '{}' ({}) does not support {} state continuity",
        descriptor.name,
        descriptor.equipment_type,
        state.domain_name()
    ))
}

/// The validated continuity state of an event-driven appliance.
///
/// The two appliance cycle models carry different clocks, so the state is
/// split by model family: an event-based load transfers its phase and
/// remaining phase clock, and a wet appliance transfers its active phase
/// index and elapsed cycle clock. The donor's declared equipment class travels
/// with each record so a cross-appliance replacement fails closed.
#[derive(Clone, Debug, PartialEq)]
pub enum ApplianceContinuityState {
    /// State for an event-driven load (`Cooking Range`, `Microwave`, or a
    /// generic `EventBasedLoad`).
    EventBasedLoad(EventBasedLoadContinuityState),
    /// State for a multi-phase wet appliance (`Clothes Dryer`,
    /// `Clothes Washer`, `Dishwasher`).
    WetAppliance(WetApplianceContinuityState),
}

impl ApplianceContinuityState {
    /// The donor's declared equipment class, used to reject a replacement of
    /// another appliance class.
    #[must_use]
    pub fn equipment_class(&self) -> &str {
        match self {
            Self::EventBasedLoad(state) => &state.equipment_class,
            Self::WetAppliance(state) => &state.equipment_class,
        }
    }
}

/// The continuity state of an event-driven load's stochastic cycle.
///
/// The phase clock is captured as the donor's remaining seconds and the
/// duration of the phase those seconds belong to, so a same-duration
/// replacement receives the exact remaining seconds and a different-duration
/// replacement receives the same fraction of its own phase duration.
#[derive(Clone, Debug, PartialEq)]
pub struct EventBasedLoadContinuityState {
    /// The donor's declared equipment class.
    pub equipment_class: String,
    /// The donor's phase at replacement time.
    pub phase: EventBasedLoadPhase,
    /// Duration of the donor's current phase `[s]`; zero while `Idle`.
    pub phase_duration_s: f64,
    /// Seconds remaining in the donor's current phase `[s]`; zero while `Idle`.
    pub remaining_phase_s: f64,
    /// Whether the donor's active clock belongs to deterministic schedule
    /// replay rather than the stochastic fallback's configured phase.
    pub replay_driven: bool,
    /// The donor's stochastic stream identity.
    pub rng_stream: RngStream,
    /// Start draws already taken from the stream.
    pub rng_draws: u64,
    /// Mutable position of the donor's event-window schedule source.
    pub event_window_source_state: ScheduleSourceState,
    /// Mutable position of the donor's event-probability schedule source.
    pub event_probability_source_state: ScheduleSourceState,
}

/// The phase of an [`EventBasedLoad`](crate::event_load::EventBasedLoad) cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventBasedLoadPhase {
    /// Idle, waiting for the next event.
    Idle,
    /// Active event dwell.
    Active,
    /// Post-event cooldown.
    Cooldown,
}

/// The continuity state of a wet appliance's multi-phase cycle.
#[derive(Clone, Debug, PartialEq)]
pub struct WetApplianceContinuityState {
    /// The donor's declared equipment class.
    pub equipment_class: String,
    /// Whether a cycle was running at replacement time.
    pub active: bool,
    /// Index of the donor's current cycle phase; zero while inactive.
    pub phase_index: usize,
    /// Duration of the donor's current phase `[s]`; zero while inactive.
    pub phase_duration_s: f64,
    /// Seconds elapsed in the donor's current phase `[s]`; zero while inactive.
    pub elapsed_in_phase_s: f64,
    /// The donor's stochastic stream identity.
    pub rng_stream: RngStream,
    /// Start draws already taken from the stream.
    pub rng_draws: u64,
    /// Mutable position of the donor's event-window schedule source.
    pub event_window_source_state: ScheduleSourceState,
    /// Mutable position of the donor's event-probability schedule source.
    pub event_probability_source_state: ScheduleSourceState,
}
