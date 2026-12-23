//! Typed first-law state continuity across live equipment replacement.
//!
//! A replacement is fresh by default (`StateTransferPolicy::Fresh`). A caller
//! that opts into `StateTransferPolicy::Preserve` asks the evicted equipment
//! for its typed continuity state and hands it to the initialized replacement
//! before any roster mutation commits. Equipment classes that do not model a
//! continuity contract return `None` from capture and fail closed on apply, so
//! an unsupported preserve request is rejected atomically rather than silently
//! dropping the state.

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
