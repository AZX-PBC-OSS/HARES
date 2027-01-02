//! Core simulation engine: dwelling, clock, scheduler, and checkpoint.

// The unit-test binary installs the counting allocator so the dwelling's
// snapshot-path allocation tests read real per-thread counts; it applies
// to this crate's test build alone.
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: hares_types::alloc_count::CountingAllocator =
    hares_types::alloc_count::CountingAllocator;

pub mod action_plan;
pub mod actor;
pub mod actor_registry;
pub mod actors;
mod ambient_air;
#[cfg(test)]
// The build identity's file-based git parsing, included into the test
// build beside the build script's own include of the same file.
#[path = "../build_support/git.rs"]
mod build_support;
pub mod checkpoint;
pub mod checkpoint_codec;
pub mod checksum;
pub mod clock;
pub mod diagnostics;
pub mod dwelling;
pub mod engine;
pub mod envelope_retrofit;
pub mod environment;
pub mod health;
pub mod input_schema;
pub mod invariants;
pub mod model_metadata;
pub mod observation;
#[cfg(feature = "observe")]
pub mod observer;
#[cfg(feature = "observe")]
mod observer_capture;
mod panel_headroom;
pub mod replay;
pub mod resolved;
pub mod result;
pub mod rng;
pub mod scenario;
pub mod scheduler;
pub mod step_counts;
pub mod telemetry;
#[cfg(test)]
#[path = "../../../tests/support/temp_file.rs"]
mod temp_file;

pub use action_plan::{
    ActionColumn, ActionPlan, ActionPlanError, ActionRowError, ActionTargetCache, PreparedActionRow,
};
pub use actor::{Actor, ActorEquipment, ActorInterest, ActorTarget};
pub use actor_registry::{ActorConfig, ActorFactory, ActorRegistry};
pub use checkpoint::CHECKPOINT_VERSION;
pub use checkpoint::DwellingCheckpoint;
pub use checkpoint::FleetDwellingRuntimeState;
pub use checkpoint::RUNTIME_STATE_VERSION;
pub use checkpoint_codec::{
    CheckpointCodec, SNAPSHOT_ENVELOPE_VERSION, SNAPSHOT_HEADER_LEN, SNAPSHOT_MAGIC,
    SNAPSHOT_MIN_FRAME_LEN, SNAPSHOT_TRAILER_LEN,
};
pub use clock::{DstRule, SimClock};
pub use dwelling::COLLECTOR_AREA_PER_W;
pub use dwelling::{
    BatteryLutData, CustomEquipmentFactory, Dwelling, DwellingBlueprint, DwellingBlueprintBuilder,
    DwellingConfig, DwellingSettings, HpxmlInputs, PremiseZip, PreparedDwellingRestore, StepResult,
    ZoneLabelCache, ZoneLabelEntry, ZoneSummary, building_to_boundary_inputs,
    building_to_zone_inputs, shipped_defaults_dir,
};
pub use engine::{KernelTimer, SimulationEngine};
pub use environment::{
    EnvironmentInitOptions, EnvironmentManager, FORCE_PER_STEP_FORCING, FORCING_COMPUTATIONS,
    FORCING_NANOS, resample_weather,
};
pub use hares_equipment::{
    BatteryContinuityState, EquipmentContinuityState, EvContinuityState, HvacContinuityState,
    StateTransferPolicy, WaterHeaterContinuityState,
};
pub use hares_input::HvacStageTable;
pub use hares_input::SimulationConfig;
pub use hares_input::{InputRecord, InputRecordSource, InputRecords};
pub use hares_output::metrics::ZoneEnvelopeLoadsKwh;
pub use hares_types::{
    DuctDistributionMode, DuctSealingUpdate, HvacControllerConnectivity, HvacControllerMetadata,
    HvacControllerSnapshot, HvacControllerUpdate, HvacControllerWiring, OccupancyAssignment,
    RemoteDrAddressability, ResolvedDuctDistribution, ResolvedHvacController,
};
#[cfg(feature = "profiling")]
pub use health::{ActorTiming, ActorTimings};
pub use health::{
    ClosureRow, EnergyClosureReport, RunHealth, WarmupCheck, WarmupOutcome, WarmupResiduals,
    WarmupZoneResiduals, ZoneClosureRow,
};
pub use input_schema::input_schema;
pub use model_metadata::{
    CapabilityFlags, MODEL_METADATA_VERSION, ModelCorrection, ModelCorrectionState,
    ModelCorrectionValidity, ModelValidity, ModelValidityScope,
};
pub use observation::{FieldBinding, MissingFieldPolicy, ObservationPlan};
pub use rand_chacha::ChaCha8Rng;
pub use replay::{RecordedBuild, Replay};
pub use resolved::{
    InteriorConvectionModel, InteriorLongwaveModel, RValueSource, ResolvedBoundary, ResolvedClock,
    ResolvedDoorway, ResolvedEnvelope, ResolvedEquipment, ResolvedInfiltration, ResolvedLayer,
    ResolvedModel, ResolvedNaturalVentilation, ResolvedOpening, ResolvedOverhang, ResolvedPhysics,
    ResolvedPhysicsProfile, ResolvedWindow, ResolvedZone, SideRatioSource, WindowHeightSource,
    WindowInteriorConvectionModel,
};
pub use result::{
    BuildInfo, EquipmentProvenance, Provenance, ReportOutput, ReportResult, RunMetrics, RunResult,
    TariffRecord,
};
pub use rng::SeededStream;
pub use rng::derive_dwelling_rng;
pub use rng::derive_dwelling_rng_scenario;
pub use telemetry::DwellingTelemetry;
pub use telemetry::ObservationWarnOnce;

/// Whether `voltage_pu` is an accepted grid-voltage override: exactly `0.0`
/// (a utility outage) or a finite per-unit voltage in `[0.5, 1.5]`, the band
/// the HELICS voltage contract admits. The Python boundary and the fleet
/// restore both share this one band with the engine's `set_grid_voltage`.
#[must_use]
pub fn validate_grid_voltage_pu(voltage_pu: f64) -> bool {
    dwelling::valid_grid_voltage_override(voltage_pu)
}

#[cfg(test)]
mod tests {
    #[test]
    fn validate_grid_voltage_pu_accepts_the_override_band() {
        for accepted in [0.0, 0.5, 1.0, 1.5] {
            assert!(super::validate_grid_voltage_pu(accepted), "{accepted} pu");
        }
        for rejected in [f64::NAN, f64::INFINITY, -0.1, 0.49, 1.51, 2.0] {
            assert!(!super::validate_grid_voltage_pu(rejected), "{rejected} pu");
        }
    }
}
