//! Shared error type for cross-crate HARES domain errors.

use crate::environment::ZoneId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Top-level error grouping by subsystem domain.
#[derive(Debug, Error, Clone, PartialEq, Serialize, Deserialize)]
pub enum HaresError {
    // DEPRECATED: No genuine physics errors exist in the codebase.
    // Use only after hares-physics crate is retrofitted to return Physics errors
    // for physically impossible input conditions.
    #[error("physics error: {0}")]
    Physics(String),
    #[error("envelope error: {0}")]
    Envelope(String),
    #[error("equipment error: {0}")]
    Equipment(String),
    /// A host-implemented equipment failed during one of its trait
    /// operations, carrying the equipment's name, the operation, and the
    /// equipment's own message. Distinct from `Equipment`, which
    /// classifies a configuration or capability problem: the engine treats
    /// a host-equipment failure as fail-closed and preserves the message
    /// for the caller rather than folding it into the step-failure budget.
    #[error("host equipment '{equipment}' failed in {operation}: {message}")]
    HostEquipment {
        equipment: String,
        operation: String,
        message: String,
    },
    #[error("io error: {0}")]
    Io(String),
    #[error("control error: {0}")]
    Control(String),
    #[error("dwelling error: {0}")]
    Dwelling(String),
    /// Runtime simulation-state error (e.g. stepping past the configured
    /// end, or stepping a dwelling that permanently failed). Distinct from
    /// `Dwelling`, which covers configuration/construction problems: this
    /// variant maps to Python's `HaresSimulationError` (a `RuntimeError`)
    /// rather than `HaresConfigError` (a `ValueError`).
    #[error("simulation error: {0}")]
    Simulation(String),
    #[error("tariff error: {0}")]
    Tariff(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    /// A thermostat switching band (an HVAC hysteresis or a water-heater
    /// tank deadband, configured, signalled or restored) outside the range
    /// of its thermostat class; see [`crate::thermostat_band`].
    #[error(
        "{field} = {value_c} °C is not a {class:?} thermostat band: {reason}",
        reason = class.violation(*value_c)
    )]
    ThermostatBand {
        field: String,
        value_c: f64,
        class: crate::ThermostatBandClass,
    },
    /// A demand-response pre-conditioning event the dwelling cannot serve,
    /// refused when the actor is registered or supplied, or when a
    /// replacement under the target's name would leave it so: a unit
    /// serving both setpoints with no direction named, a direction the unit
    /// does not serve, a target without a thermostat, a named target not in
    /// the dwelling, or a direction on a delta that relaxes or is not
    /// finite.
    #[error("DR actor '{actor}' cannot pre-condition '{target}': {reason}")]
    PreconditioningAxis {
        actor: String,
        target: String,
        reason: String,
    },
    /// A required input that has no default, missing from `owner`'s
    /// configuration.
    #[error("{owner}: required input '{field}' is missing and has no default")]
    MissingInput { owner: String, field: String },
    /// A solar override timestep without an entry for a PV array's
    /// orientation surface, which the PV needs to step.
    #[error(
        "solar override timestep {timestep} has no entry for PV surface {surface_id}: \
         an override must carry every PV array's orientation surface"
    )]
    SolarOverrideMissingSurface { timestep: usize, surface_id: u32 },
    #[error("invariant violation in '{check_name}': value={value:.6e}, tolerance={tolerance:.6e}")]
    InvariantViolation {
        check_name: String,
        value: f64,
        tolerance: f64,
    },
    #[error("NaN detected in '{value_name}' at step {step_index} (zone {zone_id:?})")]
    NanDetected {
        step_index: u64,
        zone_id: Option<ZoneId>,
        value_name: String,
    },
    #[error(
        "negative delivered energy: '{field}'={value:.6e} W at step {step_index} (zone {zone_id:?})"
    )]
    NegativeDeliveredEnergy {
        zone_id: Option<ZoneId>,
        field: String,
        value: f64,
        step_index: u64,
    },
    /// Equipment was rejected before joining a dwelling: every rejected
    /// add or replace returns this variant, with the rejection in `reason`.
    /// `warnings` are the warnings the equipment raised during its own
    /// initialisation (possibly none), in the run warning log's format: the
    /// equipment never joined, so they belong to the caller rather than to
    /// the run.
    #[error("{reason}{}", rejected_equipment_warnings(warnings))]
    RejectedEquipment {
        reason: Box<HaresError>,
        warnings: Vec<String>,
    },
    /// An equipment parameter, from the input or an override, that the
    /// equipment cannot take: a key it does not read, or a value of the
    /// wrong type for the key.
    #[error("equipment '{equipment}': parameter '{key}' {reason}")]
    InvalidEquipmentParameter {
        equipment: String,
        key: String,
        reason: String,
    },
    /// A report's batch callback failed: the run ends at the flush where
    /// the callback raised, with the callback's own message carried in
    /// `message`.
    #[error("callback error for report '{report}': {message}")]
    Callback { report: String, message: String },
    /// A counted health event crossed the run's health policy limit for
    /// it: the run ends naming the event, the step (None for an event
    /// during warm-up or for the convergence check at its end), the source
    /// (the equipment or actor that produced the event), the run-total
    /// count and the limit it crossed. The source field is `origin`: a
    /// thiserror field named `source` becomes the error chain's source,
    /// which a name is not. The Display and the Python exception's
    /// attribute name it `source`.
    #[error(
        "health policy: {event:?} from '{source}'{step_suffix}: count {count} exceeds the limit {limit}",
        source = origin.as_str(),
        step_suffix = step_index.map(|s| format!(" at step {s}")).unwrap_or_default()
    )]
    HealthPolicyViolation {
        event: crate::HealthEvent,
        step_index: Option<u64>,
        origin: String,
        count: u64,
        limit: u64,
    },
    /// A finished run cannot be exported for exact replay: the dwelling
    /// was changed in a way a replay cannot rebuild (each category
    /// recorded once, in the order first seen). Naming every category
    /// lets the caller fix them all in one pass.
    #[error(
        "the run is not replayable: {}",
        blockers.iter().map(ReplayBlocker::as_str).collect::<Vec<_>>().join("; ")
    )]
    NotReplayable { blockers: Vec<ReplayBlocker> },
    /// A replay export names a scenario script as the run's driver and
    /// its events applied external inputs: the export carries the
    /// script's identity (its declared name and the digest over its
    /// content) but not those inputs, so a replay from the export alone
    /// would silently run a different scenario. Raised when such an
    /// export is loaded; the exact replay is re-running the script,
    /// which the replay API cannot do.
    #[error(
        "the replay export names the driving script '{name}' ({sha256}): the external inputs \
         it applied are not stored, so an exact replay must re-run the script"
    )]
    ReplayDriverScript { name: String, sha256: String },
    /// A restore whose own rollback failed: the dwelling's component state
    /// could not be returned to its pre-call value and is now inconsistent.
    /// Callers must treat the dwelling as corrupted rather than as a clean
    /// restore failure, because the state it holds is neither the
    /// checkpoint's nor the pre-call run's.
    #[error("dwelling state is corrupted by a failed restore rollback: {0}")]
    DwellingCorrupted(String),
}

/// Why a run cannot be exported for exact replay: one category per way
/// the dwelling was changed after its build, each recorded the first
/// time it happened (`03-output-reporting.md` OR-16).
///
/// A warning the caller pushed in (`Dwelling::push_warning`, the
/// injected-warning surface's producer) records no blocker: it changes
/// no frame, metric or bill the export carries. A replayed run's
/// warning record will not carry caller-pushed entries.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayBlocker {
    /// A `DwellingBlueprintBuilder` mutator changed the parsed equipment
    /// before the blueprint froze, so the run's equipment is not the
    /// inputs' resolution a replay would rebuild.
    #[error("the blueprint's parsed equipment was edited before the build")]
    BlueprintEdited,
    /// Equipment or its lookup tables changed after the build.
    #[error("the dwelling's equipment changed after the build")]
    EquipmentChanged,
    /// An actor registered by the caller, or a custom domain solver the
    /// caller installed (caller code the run steps with): a replay
    /// rebuilds the auto-registered actors and installs no solver, not
    /// the caller's.
    #[error("a caller-registered actor is on the dwelling")]
    CallerActor,
    /// A control signal, dispatch, price signal, grid voltage, runtime
    /// occupancy or operable-window override, or clamped action count was
    /// pushed in by the caller (the gym's actions included): inputs no export carries.
    #[error("the run took caller-supplied inputs")]
    ExternalInput,
    /// The dwelling's state was restored from a checkpoint or snapshot,
    /// or a caller drove its own warm-up: the run continues state no
    /// export carries.
    #[error("the dwelling's state was restored from outside the run")]
    StateRestored,
    /// A tariff replaced one attached earlier in the run: the switch
    /// closed the outgoing period with the outgoing tariff's accruals
    /// through the run's own steps, which no export carries.
    #[error("the tariff was replaced after an earlier attach")]
    TariffReplaced,
    /// The dwelling was built with a `ZoneManifest` sidecar, which the
    /// replay export does not carry: the exported inputs would rebuild the
    /// unpartitioned legacy building rather than the run's zones.
    #[error("the dwelling was built with a zone manifest sidecar")]
    ZoneManifest,
}

impl ReplayBlocker {
    /// The category's name in error messages and exports.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BlueprintEdited => "blueprint edited",
            Self::EquipmentChanged => "equipment changed",
            Self::CallerActor => "caller actor",
            Self::ExternalInput => "external input",
            Self::StateRestored => "state restored",
            Self::TariffReplaced => "tariff replaced",
            Self::ZoneManifest => "zone manifest",
        }
    }
}

fn rejected_equipment_warnings(warnings: &[String]) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(" (the rejected equipment warned: {})", warnings.join("; "))
    }
}

/// Per-dwelling error wrapper for fleet-level error isolation.
#[derive(Debug, Error, Clone, PartialEq, Serialize, Deserialize)]
pub enum SimError {
    #[error("simulation error: {0}")]
    Physics(HaresError),
    #[error("panic: {0}")]
    Panic(String),
    #[error("timeout")]
    Timeout,
}

#[cfg(test)]
mod tests {
    use super::{HaresError, SimError};
    use crate::ZoneId;

    #[test]
    fn error_round_trips_through_json() {
        let err = HaresError::Physics("invalid timestep".to_string());
        let json = serde_json::to_string(&err).expect("serialize error");
        let decoded: HaresError = serde_json::from_str(&json).expect("deserialize error");
        assert_eq!(decoded, err);
    }

    #[test]
    fn all_error_variants_round_trip_through_json() {
        let errors = vec![
            HaresError::Physics("invalid timestep".to_string()),
            HaresError::Envelope("missing surface".to_string()),
            HaresError::Equipment("unknown id".to_string()),
            HaresError::HostEquipment {
                equipment: "MyHeater".to_string(),
                operation: "step".to_string(),
                message: "the pump is dry".to_string(),
            },
            HaresError::Io("file not found".to_string()),
            HaresError::Control("unsupported signal".to_string()),
            HaresError::Dwelling("missing window U-factor".to_string()),
            HaresError::Tariff("invalid rate".to_string()),
            HaresError::InvariantViolation {
                check_name: "thermal_balance".to_string(),
                value: 1.23,
                tolerance: 0.001,
            },
            HaresError::NanDetected {
                step_index: 42,
                zone_id: Some(ZoneId(1)),
                value_name: "q_sum".to_string(),
            },
            HaresError::NegativeDeliveredEnergy {
                zone_id: Some(ZoneId(1)),
                field: "hvac_heating_w".to_string(),
                value: -500.0,
                step_index: 10,
            },
            HaresError::InvalidState("equipment already initialized".to_string()),
            HaresError::RejectedEquipment {
                reason: Box::new(HaresError::Equipment("duplicate name".to_string())),
                warnings: vec!["Battery: init warning".to_string()],
            },
            HaresError::RejectedEquipment {
                reason: Box::new(HaresError::Dwelling("not found".to_string())),
                warnings: Vec::new(),
            },
            HaresError::InvalidEquipmentParameter {
                equipment: "Cooking Range".to_string(),
                key: "sensibel_gain_fraction".to_string(),
                reason: "is not a parameter this equipment reads".to_string(),
            },
            HaresError::ThermostatBand {
                field: "hysteresis_c".to_string(),
                value_c: 0.0,
                class: crate::ThermostatBandClass::Cycling,
            },
            HaresError::Callback {
                report: "timestep".to_string(),
                message: "the store is full".to_string(),
            },
            HaresError::HealthPolicyViolation {
                event: crate::HealthEvent::PortRollback,
                step_index: Some(7),
                origin: "FlakyEq".to_string(),
                count: 1,
                limit: 0,
            },
        ];
        for err in errors {
            let json = serde_json::to_string(&err).expect("serialize error");
            let decoded: HaresError = serde_json::from_str(&json).expect("deserialize error");
            assert_eq!(decoded, err);
        }
    }

    /// Verify the deprecated Physics variant still serializes and deserializes
    /// correctly. The variant must remain in the enum for compatibility with
    /// existing serialized data and for future hares-physics crate retrofitting.
    #[test]
    fn deprecated_physics_variant_round_trips_through_json() {
        let err = HaresError::Physics("physically impossible temperature".to_string());
        let json = serde_json::to_string(&err).expect("serialize deprecated physics");
        let decoded: HaresError =
            serde_json::from_str(&json).expect("deserialize deprecated physics");
        assert_eq!(decoded, err);
        assert!(json.contains("physically impossible temperature"));
    }

    #[test]
    fn rejected_equipment_displays_its_reason_and_any_warnings() {
        let reason = HaresError::Equipment("duplicate name".to_string());
        let bare = HaresError::RejectedEquipment {
            reason: Box::new(reason.clone()),
            warnings: Vec::new(),
        };
        let warned = HaresError::RejectedEquipment {
            reason: Box::new(reason.clone()),
            warnings: vec!["a: w1".to_string(), "a: w2".to_string()],
        };
        assert_eq!(bare.to_string(), reason.to_string());
        assert_eq!(
            warned.to_string(),
            format!("{reason} (the rejected equipment warned: a: w1; a: w2)")
        );
    }

    #[test]
    fn sim_error_round_trips_through_json() {
        let errors = vec![
            SimError::Physics(HaresError::Physics("bad timestep".to_string())),
            SimError::Panic("thread panicked".to_string()),
            SimError::Timeout,
        ];
        for err in errors {
            let json = serde_json::to_string(&err).expect("serialize sim error");
            let decoded: SimError = serde_json::from_str(&json).expect("deserialize sim error");
            assert_eq!(decoded, err);
        }
    }
}
