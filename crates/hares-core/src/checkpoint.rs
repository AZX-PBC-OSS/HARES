//! Simulation checkpoint schema and file I/O.
//!
//! The checkpoint carries the run's state, never its inputs. It holds no
//! HPXML document, no schedule (generated or parsed), no simulation
//! config, no settings overrides or patches, and no scenario spec. A
//! restore is over a dwelling rebuilt from the caller's current inputs and
//! settings, and that rebuild runs the current validation before a
//! checkpoint byte is read: a form a tightened validation refuses (a
//! distribution whose closed form leaves the finite f64 range, a record
//! with a repeated value name or an orphan target, a reserved equipment
//! stream identity) fails that build, naming it, so no older checkpoint
//! can admit it and there is no saved spec to re-validate. The version
//! history on [`CHECKPOINT_VERSION`] gates the state schemas alone, and
//! the shape's fingerprint pin holds every section to that list: a new
//! section is a version bump. The generated schedule is the same story:
//! the draws are build-time constants, so a restored home rebuilds them
//! under the same (master seed, scenario, building) key and holds the
//! checkpointed home's schedule bitwise
//! (`a_checkpoint_restore_keeps_the_drawn_schedule`).

use std::fs;
use std::path::Path;

use crate::checksum;
use crate::telemetry::ObservationWarnOnce;
use hares_control::{DispatchRequest, DispatchTarget};
use hares_envelope::ThermalSnapshot;
use hares_input::PhysicsProfile;
use hares_types::{
    BusId, BusbarRule, ElectricalService, ElectricalStandard, ElectricalSummary, EquipmentId,
    GridState, HaresError, OperatingMode, PriceSignal, ReplayBlocker, ServicePhase,
    SubBusGridState, ZoneId,
};
use serde::{Deserialize, Serialize};

pub use crate::checkpoint_codec::{
    CheckpointCodec, SNAPSHOT_ENVELOPE_VERSION, SNAPSHOT_HEADER_LEN, SNAPSHOT_MAGIC,
    SNAPSHOT_MIN_FRAME_LEN, SNAPSHOT_TRAILER_LEN,
};

/// Bump whenever checkpoint schema or state encoding changes. The test
/// `checkpoint_shape_is_pinned_to_its_version` pins a fingerprint of the
/// type-derived serde schema to this version, so a schema change fails it
/// until the version is bumped and the fingerprint re-pinned.
///
/// v7: `actor_states` entries became [`ActorStateCheckpoint`] records
/// carrying a per-actor schema version, and `EvDriverSnapshot` gained the
/// `drive_cancelled` counter in the same change — checkpoints written by
/// v6 builds are rejected by the version gate in [`DwellingCheckpoint::load`].
///
/// v8: `equipment_states` entries became [`EquipmentStateCheckpoint`]
/// records carrying the equipment's name and id, and restore validates
/// both against the live equipment — checkpoints written by v7 builds
/// (positionally-indexed opaque blobs) are rejected by the version gate.
///
/// v10 (the fold of the two v9-claiming branches): event-load equipment
/// state records its random stream (key and stream nonce) instead of the
/// key alone, and the thermal solver's state became one
/// [`ThermalSnapshot`] record, which carries the last step's coupling
/// terms the ideal-capacity solve reads, the ventilation recovery
/// effectiveness the next step reads, and the ideal-capacity failure
/// counts and last-good capacities its degraded fallback reads; the
/// snapshot carries its own `schema_version`
/// ([`hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION`]), validated
/// independently of this constant.
///
/// v11: `next_ev_driver_stream` carries the built-in EV driver stream
/// cursor; checkpoints written by v10 builds are rejected by the version
/// gate.
///
/// v12: `tariff_state` carries the tariff evaluator's full mutable state
/// (the tariff, its horizon, the price-index position and the open billing
/// period with its accruals and demand-window history) as a versioned
/// JSON payload, for runs with a tariff attached, so a resumed dwelling
/// prices and bills the post-resume steps exactly as the continuous run;
/// a mid-run attached or replaced tariff bills from the period containing
/// the attach or switch step. Checkpoints written by v11 builds are
/// rejected by the version gate. The payload carries its own schema
/// version ([`hares_tariff::TARIFF_SNAPSHOT_SCHEMA_VERSION`]), validated
/// independently of this constant.
///
/// v14: the thermal snapshot carries the per-zone non-HVAC share of the
/// zone sensible input column the next ideal-capacity solve estimates from
/// (the `ThermalSnapshot`'s `non_hvac_zone_input_w`; the snapshot's own
/// schema version is unchanged at 1 because v1 was never released in a
/// build without the field).
/// Checkpoints written by v13 builds are rejected by the version gate.
///
/// v15: the checkpoint carries everything else the run needs to continue
/// seamlessly — the closed billing periods' summaries, the run metrics'
/// accumulator (present exactly when the run requested metrics), every
/// `Memory` report's row stream with its counters, the run health totals
/// and the warning record (both bounded buffers and their dropped
/// counts) — so a run checkpointed mid-year and resumed finishes bitwise
/// to the continuous run in every output surface. Checkpoints written by
/// v14 builds are rejected by the version gate.
///
/// v16: each report's row-stream section carries the chunk size the
/// writing run's recorder flushed at, and a restoring recorder built at
/// another chunk size is a typed refusal (the same rows would rebuild
/// into batches of different shapes, so the resumed frames would not be
/// the writing run's bitwise). Checkpoints written by v15 builds are
/// rejected by the version gate.
///
/// v17: the metrics section carries the time resolution it was written
/// at, and a restoring run at another is a typed refusal (the input plan
/// is resolution-free, and two distinct resolutions can size the rolling
/// peak's ring identically). Checkpoints written by v16 builds are
/// rejected by the version gate.
///
/// v19: the run health totals carry the cross-tier deadband event count
/// (the runtime collision the init's static deadband check cannot see),
/// the count's equipment-side counter in `EquipmentHealthCounts` beside
/// it. Checkpoints written by v18 builds are rejected by the version gate.
///
/// v20: the run state is SI (B-14's run-state commit): the billing
/// state's cumulative energies and peaks, the metrics calculator's
/// accumulators, the equipment run states and the electrical summary
/// hold J, W and VAR, and the checkpoint sections carrying them carry
/// the SI names. Checkpoints written by v19 builds are rejected by the
/// version gate.
///
/// v21: every stochastic schedule source rides in the checkpoint - the
/// water heaters' draw, mains and appliance sources, and the EV driver's
/// four driving sources (miles, departure, trip duration, arrival) - so
/// a restore continues every draw where the saved run left it and a
/// reseed re-derives every source from the new key. Checkpoints written
/// by v20 builds are rejected by the version gate.
///
/// v22: `RunHealth` carries `discarded_state_energy_wh`, the kept state
/// energy a tolerated equipment-step failure's rollback cannot account
/// for. The counter is run bookkeeping, not physics state, but the type
/// rides the checkpoint's schema, so the fingerprint moves. Checkpoints
/// written by v21 builds are rejected by the version gate.
///
/// v23: `RunHealth` carries `energy_closure`, the run's energy-closure
/// report: the integrated thermal balance the per-step invariant bounds,
/// stated in Wh so the tolerance's silent per-step bias is visible in the
/// run total. Run bookkeeping again, but the schema rides the checkpoint,
/// so the fingerprint moves. Checkpoints written by v22 builds are
/// rejected by the version gate.
///
/// v24: the closure report's gains and conduction columns are gone: they
/// were the step map's affine decomposition against a 0 C boundary
/// reference, not physical quantities (a 9.2 MWh/yr fixture read 1,056.3
/// MWh on each), and the row's gross flux is `tolerance_gross_wh`, named
/// for the tolerance whose relative term scales with it. The row carries
/// the stored change, the delivered end-uses, the tolerance's gross and
/// the residual. Run bookkeeping again, but the schema rides the
/// checkpoint, so the fingerprint moves. Checkpoints written by v23
/// builds are rejected by the version gate.
///
/// v25: `RunHealth` carries `ideal_capacity_unsolved_steps`, the
/// ideal-path HVAC steps the pipeline starved of a solved capacity. The
/// counter is run bookkeeping, not physics state, but the checkpoint
/// carries the run's health totals, so the field's type rides the
/// checkpoint's schema and the fingerprint moves. (`EquipmentHealthCounts`
/// carries the same name as its per-step drain into that total; it is not
/// checkpointed itself.) Checkpoints written by v24 builds are rejected by
/// the version gate.
///
/// v26: the between-steps state of the electrical and thermal solvers
/// rides the checkpoint. The electrical domain carries the aggregate
/// solver's last solve (the net active and reactive powers its
/// `net_active_w`/`net_reactive_var` report) and the island imbalance
/// accounting derived from that net (`island_unserved_w`/`island_excess_w`):
/// the between-steps reads (the gym observation's
/// `total_power_w`/`reactive_power_var`, the telemetry's totals and island
/// fields, the Python env dict) read the solver's stale last solve and the
/// step's imbalance, and a restore without the section handed them the
/// rebuild's warm-up values. The thermal domain carries the last step's
/// active ventilation-flow variant, which the first post-restore
/// ideal-capacity solve reads before the envelope re-selects it, and the
/// mechanical ventilation forced flow the same solve reads (both are
/// per-step propagations from the ventilation equipment a restore lands
/// between). Checkpoints written by v26 builds are rejected by the
/// version gate.
///
/// v28: the electrical domain carries the per-bus and per-island-component
/// breakdown of the last solve, and the per-bus switchover-unserved
/// energy. The multi-bus model's between-steps reads (the per-bus
/// telemetry and output columns, the switchover energy a transfer step
/// booked) read this breakdown, and a restore without it handed them the
/// rebuild's warm-up values. Checkpoints written by v27 builds are
/// rejected by the version gate.
///
/// v29: the electrical domain carries the environment's committed grid
/// view resolved at the checkpoint step: the island-formed main bus
/// voltage and energization fraction and every declared sub-bus's island
/// and energization state. The between-steps bus reads (the Python env
/// dict's `grid_buses`, the observation's per-bus energization) read this
/// view, and a restore without it handed them the rebuild's override
/// defaults until the next step re-resolved the grid. Checkpoints written
/// by v28 builds are rejected by the version gate.
///
/// v30: the envelope's slab boundaries take the ISO 13370 reduced
/// annual-harmonic ground model, so a dirt crawlspace floor assembles no
/// concrete capacitor (1 -> 0) and every slab drives a ground node at its
/// own equivalent Kusuda depth. A mixed dwelling therefore carries a
/// different set of per-depth ground columns and a differently shaped
/// last-step input vector, so a restored v29 thermal state would index
/// the rebuilt network's columns wrongly. Checkpoints written by v29
/// builds are rejected by the version gate.
///
/// v31: the metrics plan carries independent scheduled and runtime setpoint
/// tiers for each thermostat axis, the exact indoor-temperature slot and the
/// resolved deadband. The accumulator records whether any finite setpoint was
/// written and renames the partial-setpoint row counter to match its per-axis
/// semantics. Checkpoints written by v30 builds are rejected by the version
/// gate.
///
/// v32: the metrics accumulator counts HVAC heating and cooling active
/// steps (finite delivered readings above the floating-point noise floor) so
/// a resumed run reproduces the runtime fractions and guarded seasonal COP
/// and EER of the continuous run. The two counters travel in the
/// accumulator snapshot, changing the checkpoint schema. Checkpoints written
/// by v31 builds are rejected by the version gate.
///
/// v33: the thermal snapshot carries the pre-projection input vector the
/// next ideal-capacity solve folds the interior convection transfer against,
/// so a restored solver reproduces the written run's first capacity before the
/// next prepare rebuilds the step inputs. The new field changes the
/// checkpoint schema. Checkpoints written by v32 builds are rejected by the
/// version gate.
///
/// v34: production StarMesh inter-zone exterior faces conduct to the
/// adjacent zone's radiation star, changing the assembled A-matrix
/// conductance, and experimental ScriptF wiring grows the per-step input
/// vector with the unconditioned-zone and inter-zone surface columns. Both
/// change the restored solver's numeric state, so a v33 checkpoint's saved
/// input vector and node conductances no longer describe the rebuilt
/// network. The serde schema is unchanged (the input and LWR vectors keep
/// their types); only the version gate moves. Checkpoints written by v33
/// builds are rejected by the version gate.
///
/// v35: the electrical section carries the dwelling's live electrical
/// service (the seven fields of [`ElectricalServiceCheckpoint`]), so a
/// panel upgrade applied mid-run survives checkpoint and fleet snapshot
/// restore. The new field changes the checkpoint schema. Checkpoints
/// written by v34 builds are rejected by the version gate.
///
/// v36: the checkpoint carries the dwelling's runtime
/// `occupancy_multiplier`, and the thermal snapshot (schema v5) carries the
/// runtime operable-window `natural_ventilation_open_fraction_override`, so
/// both latched runtime controls survive checkpoint restore. The new fields
/// change the checkpoint schema. Checkpoints written by v35 builds are
/// rejected by the version gate.
///
/// v37: the thermal snapshot (schema v6) carries typed full-column coupling
/// records and a separate optional legacy diagonal coupling list for the
/// experimental per-step film correction. Checkpoints written by v36 builds
/// are rejected by the version gate.
///
/// v38: the thermal snapshot (schema v7) carried the prepare build's non-HVAC
/// port share and the previous integrate's late-arrival equipment share that
/// the ideal-capacity solve nets, so a resumed dwelling delivers the same
/// HVAC share as the continuous run. Checkpoints written by v37 builds are
/// rejected by the version gate.
///
/// v39: the thermal snapshot (schema v8) carries the full-column non-HVAC
/// port input vectors (prepare vector and late-arrival delta), including late
/// radiant and shortwave surface injections, so a resumed solve matches the
/// continuous run bit for bit. Checkpoints written by v38 builds are rejected
/// by the version gate.
///
/// v40: the thermal snapshot (schema v9) records the per-zone non-port
/// environmental zone-column injection and its explicit three-phase input
/// state (unprepared, prepared, or integrated), so a solve after integrate,
/// standalone integrate, or restore does not add the late port delta twice
/// and an unprepared snapshot cannot carry step-scoped state. Checkpoints
/// written by v39 and older builds are rejected by the version gate.
///
/// v41: the thermal snapshot (schema v10) carries each solver-owned 2D Kiva
/// ground domain's construction-order identity, face map, soil cell
/// temperatures, and pending interface temperatures in deterministic order, so
/// a restored run resumes the two-way soil-ground coupling bit-for-bit and a
/// same-shaped domain reordering fails closed. Checkpoints written by v40 and
/// older builds are rejected by the version gate.
///
/// v42: the checkpoint carries `last_external_weather`, the raw weather tick
/// that drove the most recently completed step when that step was tick-driven
/// or read an external-weather source, and `weather_tick_override`, the
/// sticky record that any accepted one-shot tick drove a completed step of
/// the run. A restore re-evaluates the recorded tick to rebuild `latest_env`
/// at the previous step bitwise; it is never reused as the next step's
/// runtime input. The thermal snapshot (schema v11) carries the step-start
/// frozen doorway mixing records and the per-zone mechanical ventilation
/// forced flows sorted by zone, and the metrics plan/accumulator section
/// carries per-zone inputs and per-zone accumulators, so multi-zone runs
/// resume with identical doorway exchange, per-zone ventilation flows,
/// per-zone metrics, and first post-restore ideal capacities. Checkpoints
/// written by v41 and older builds are rejected by the version gate.
///
/// v43: the metrics section's per-zone inputs carry the `multi_head` flag and
/// the three multi-head column slots, and its per-zone accumulators carry
/// `hvac_electric_j`, `unmet_heating_j`, and `unmet_cooling_j` for the
/// multi-head zone metrics. Checkpoints written by v42 and older builds are
/// rejected by the version gate.
///
/// v44: the checkpointed run health's warm-up residuals carry
/// `failing_zones`, each failing zone's own four residuals and the
/// `WarmupCheck` values it failed, so a restored run reports the same
/// failing-zone diagnostics the run recorded. The new field and nested
/// `WarmupZoneResiduals`/`WarmupCheck` types change the schema. Checkpoints
/// written by v43 and older builds are rejected by the version gate.
///
/// v45: the checkpoint records the run's top-level `physics_profile`
/// (`accurate` or `fast`), and restore validates it against the restoring
/// dwelling's configured profile before thermal validation or mutation.
/// Checkpoints written by v44 and older builds are rejected by the version
/// gate; a checkpoint whose profile is absent or unknown fails full
/// deserialization, and a checkpoint for another profile is refused with a
/// typed profile-mismatch error.
pub const CHECKPOINT_VERSION: u32 = 45;

/// One equipment's checkpointed state, identity-keyed.
///
/// `name` and `equipment_id` are recorded from the equipment's descriptor
/// at save time and both are validated on restore: state is matched to
/// equipment by name, and the id must agree. A spec reorder between save
/// and restore (or any other identity drift) is then a typed error naming
/// both sides — never state silently loading into the wrong equipment,
/// which is what the positional `zip` this record replaced could do (and
/// did, invisibly, for any reordered equipment set).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EquipmentStateCheckpoint {
    /// Equipment instance name, matched against `descriptor().name` on
    /// restore.
    pub name: String,
    /// Equipment id at save time, matched against `descriptor().id` on
    /// restore. Ids are deterministic from spec order, so an id mismatch
    /// is direct evidence the equipment set or its order changed between
    /// save and restore.
    pub equipment_id: u32,
    /// Consecutive failed steps of this equipment at save time.
    pub consecutive_step_failures: u32,
    /// Opaque state blob from `Equipment::save_state()`.
    pub blob: Vec<u8>,
}

/// One actor's checkpointed decision-state.
///
/// `schema_version` is recorded from
/// [`Actor::checkpoint_version`](crate::Actor::checkpoint_version) at save
/// time and validated against the live actor's version on restore, so an
/// actor whose snapshot schema changed is rejected at the checkpoint
/// boundary with a version-mismatch error naming the actor — the actor-side
/// counterpart of the equipment's per-equipment `checkpoint_version()` /
/// `load_versioned` gate (`hares-equipment/src/serial.rs`). Without it, an
/// actor snapshot could gain a field with no gate of its own: the only
/// protection was this file's `format_version`, so an actor-only schema
/// change surfaced as a raw postcard decode failure deep inside the
/// actor's `load_state` instead of as a version mismatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActorStateCheckpoint {
    /// Actor name, matched against `Actor::name()` on restore.
    pub name: String,
    /// Schema version of `blob`, from `Actor::checkpoint_version()` at save
    /// time. Must equal the live actor's version on restore.
    pub schema_version: u32,
    /// Opaque actor state blob from `Actor::save_state()`. Actors with no
    /// mutable state contribute an empty blob.
    pub blob: Vec<u8>,
}

/// Serializable snapshot of all state required to resume a dwelling run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DwellingCheckpoint {
    pub format_version: u32,
    pub bldg_id: i64,
    /// The physics profile that wrote this checkpoint. Required on
    /// deserialization (no default): a restore validates it against the
    /// restoring dwelling's configured profile before thermal validation or
    /// any state mutation, so cross-profile restores fail closed instead of
    /// reaching length or legacy-migration paths.
    pub physics_profile: PhysicsProfile,
    pub timestep_index: u64,
    /// The environment's actor-facing equipment snapshots: the previous
    /// step's telemetry and typed core outputs the actors read. Rebuilding
    /// them from the restored equipment would hand the actors the
    /// equipment's committed state where the saved run's actors read the
    /// freshest committed snapshot at save time - a different thing
    /// whenever an equipment's telemetry and its committed state diverge
    /// (an init-time default never stepped) - so the restore overwrites the
    /// maps with these. A host equipment's nullable telemetry withdrawal
    /// is encoded as an omitted channel: its private NaN marker cannot
    /// ride JSON, and an absent key has the same `get` semantics.
    #[serde(default)]
    pub env_equipment_telemetry: std::collections::HashMap<String, hares_types::Telemetry>,
    #[serde(default)]
    pub env_equipment_core:
        std::collections::HashMap<hares_types::EquipmentId, hares_types::CoreOutput>,
    /// Per-equipment state, identity-keyed. Each entry carries the
    /// equipment's name and id alongside its opaque state blob; restore
    /// matches by name and validates the id before handing the blob to
    /// `Equipment::load_state` (see [`EquipmentStateCheckpoint`]).
    pub equipment_states: Vec<EquipmentStateCheckpoint>,
    pub rng_state: [u8; 32],
    /// The thermal solver's complete mutable state, as
    /// [`ThermalSolver::snapshot_state`](hares_envelope::ThermalSolver::snapshot_state)
    /// captures it.
    pub thermal: ThermalSnapshot,
    /// Per-zone humidity ratios. Each entry is `(ZoneId, humidity_ratio)`.
    pub humidity_states: Vec<(ZoneId, f64)>,
    pub fluid_states: Vec<f64>,
    pub rng_stream: u64,
    pub rng_word_pos: u128,
    /// Actor decision-state, one per registered actor. Each entry carries
    /// the actor's name, its snapshot schema version, and its opaque state
    /// blob; the version is validated on restore before the blob is handed
    /// to the actor (see [`ActorStateCheckpoint`]).
    pub actor_states: Vec<ActorStateCheckpoint>,
    /// Prior-step electrical summary (grid, PV, base load, battery, EV)
    /// so the first post-restore step sees the same env.electrical that
    /// the original continuous run would have at the same step index.
    pub prior_electrical_summary: ElectricalSummary,
    /// Offset of the next unused built-in EV driver RNG stream. A dwelling
    /// rebuilt to resume replays only the surviving roster, not its history,
    /// so without this a driver built after the resume could take the
    /// stream of a restored driver.
    pub next_ev_driver_stream: u64,
    /// The tariff evaluator's complete mutable state, when a tariff is
    /// attached: the tariff, the horizon, the price-index position, the
    /// open billing period and its accruals and demand-window history, as a
    /// versioned JSON payload ([`hares_tariff::TariffSnapshot`]). `None`
    /// when the run has no tariff, and a dwelling restored from such a
    /// checkpoint has none either. The payload carries its own schema
    /// version ([`hares_tariff::TARIFF_SNAPSHOT_SCHEMA_VERSION`]) validated
    /// on restore, independently of this constant (the [`ThermalSnapshot`]
    /// pattern).
    pub tariff_state: Option<Vec<u8>>,
    /// Every closed billing period's summary, in close order: a restored
    /// run's billing summaries continue the written run's. A section
    /// present without a tariff section is a typed restore error (the
    /// summaries' bounds resolve in the tariff's zone).
    pub billing_summaries: Vec<hares_tariff::BillingPeriodSummarySnapshot>,
    /// The run metrics' accumulator, exact at the checkpoint step, present
    /// exactly when the run requested metrics (`SimulationConfig::metrics`):
    /// a section without the request, or the request without a section, is
    /// a typed restore error naming the section.
    pub metrics: Option<hares_output::MetricsSnapshot>,
    /// One section per configured report, in `reports` order: the report's
    /// name and its recorder's row stream. A `Memory` report's rows restore
    /// so the resumed run's frame continues the written run's; rows the
    /// restoring dwelling recorded past the checkpoint step are discarded.
    pub reports: Vec<ReportSection>,
    /// The run's health totals: the counters continue across the restore.
    pub health: crate::health::RunHealth,
    /// The electrical domain's between-steps state: the aggregate solver's
    /// last solve and the island imbalance accounting derived from it, so
    /// the restored dwelling's between-steps reads are the saved run's.
    pub electrical: ElectricalCheckpoint,
    /// The warning record: both bounded buffers and their dropped counts,
    /// so the restored run's `RunResult.warnings` and its caller's next
    /// drain continue the written run's.
    pub warnings: crate::dwelling::WarningLogSnapshot,
    /// Runtime occupancy multiplier applied to the occupancy schedule's
    /// occupant count and deposited gains, as last set by
    /// `Dwelling::set_occupancy_multiplier`. Restored by `load_checkpoint`;
    /// a building-only restore keeps the new segment's default.
    pub occupancy_multiplier: f64,
    /// The raw weather tick that drove the most recently completed step, or
    /// `None` when that step read the weather file. A restore re-evaluates
    /// this historical tick to rebuild `latest_env` at `timestep_index - 1`;
    /// it is never reused as a future step's runtime input. A file-driven
    /// step clears it, and a run-start checkpoint with warm-up disabled
    /// carries `None`. The optional authoritative fields are stored verbatim,
    /// including `dew_point_c`, and validated by [`WeatherTick::validate`].
    ///
    /// [`WeatherTick::validate`]: hares_input::WeatherTick::validate
    #[serde(default)]
    pub last_external_weather: Option<hares_input::WeatherTick>,
    /// Whether any accepted one-shot weather tick drove a completed step of
    /// the saved run. Sticky across later file-driven steps, so it can be
    /// true while `last_external_weather` is `None`; a restore installs it
    /// verbatim so the resumed run's provenance and replay refusal keep
    /// reporting the tick override. A building-state segment restore starts
    /// with `false`.
    #[serde(default)]
    pub weather_tick_override: bool,
}

/// One report's checkpoint section: its name and its recorder's row
/// stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReportSection {
    /// The report's name, matched against the restoring dwelling's
    /// configured reports.
    pub name: String,
    /// The recorder's row stream.
    pub rows: hares_output::ReportRowsSnapshot,
}

/// The electrical domain's between-steps state: the aggregate solver's
/// last solve (the net powers the observation's power fields and the
/// telemetry's totals report), the per-bus breakdown the per-bus telemetry
/// and output columns read, the island imbalance the step's own accounting
/// derived from that net, the environment's committed grid view, and the
/// live electrical service restored with the dwelling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElectricalCheckpoint {
    pub net_active_w: f64,
    pub net_reactive_var: f64,
    /// The load the island sources failed to cover at the restored step
    /// (would-be phantom import); 0.0 when not islanded.
    pub island_unserved_w: f64,
    /// The surplus generation the island could not absorb at the restored
    /// step (would-be phantom export); 0.0 when not islanded.
    pub island_excess_w: f64,
    /// The switchover-unserved energy (J) across every bus at the restored
    /// step: active energy loads could not consume because an immediate
    /// island transfer energized their bus for only part of the step.
    pub switchover_unserved_energy_j: f64,
    /// The per-bus breakdown of the restored step: the main bus first, then
    /// each declared sub-bus in ascending id order. The aggregate sums
    /// above are the sum of these entries.
    pub buses: Vec<ElectricalBusCheckpoint>,
    /// The per-island-component imbalance of the restored step, one entry
    /// per topology component in canonical root-bus order, all zero when no
    /// component is islanded. The aggregate sums above are the sum of these
    /// entries.
    pub island_components: Vec<ElectricalIslandCheckpoint>,
    /// The environment grid view resolved at the restored step.
    pub grid: GridStateCheckpoint,
    /// The live electrical service at the restored step: the panel
    /// topology, voltages, standard, busbar rule and declared ampacities.
    /// Restored through the dwelling's validated electrical-service funnel
    /// so a mid-run panel upgrade survives the restart.
    pub service: ElectricalServiceCheckpoint,
}

/// Serializable form of [`ElectricalService`]: the plain derived seven-field
/// record carried by [`ElectricalCheckpoint`].
///
/// [`ElectricalService`]'s own `Deserialize` accepts a preset string or an
/// explicit table through `deserialize_any`, which `serde_reflection`
/// cannot trace. This record fixes the field layout the checkpoint schema
/// pin covers. Conversion is lossless: every field is carried verbatim and
/// revalidated through [`ElectricalService::validate`] on the way back.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ElectricalServiceCheckpoint {
    /// The service's phase topology.
    pub phase: ServicePhase,
    /// Nominal line-to-neutral voltage in volts.
    pub line_to_neutral_v: f64,
    /// Nominal line-to-line voltage in volts, absent for single phase.
    pub line_to_line_v: Option<f64>,
    /// The installation standard the service follows.
    pub standard: ElectricalStandard,
    /// The interconnection rule a distributed source must satisfy.
    pub busbar_rule: BusbarRule,
    /// The main service breaker rating in amperes, when declared.
    pub main_breaker_a: Option<u32>,
    /// The busbar (panelboard) rating in amperes, when declared.
    pub busbar_rating_a: Option<u32>,
}

impl From<ElectricalService> for ElectricalServiceCheckpoint {
    fn from(service: ElectricalService) -> Self {
        Self {
            phase: service.phase,
            line_to_neutral_v: service.line_to_neutral_v,
            line_to_line_v: service.line_to_line_v,
            standard: service.standard,
            busbar_rule: service.busbar_rule,
            main_breaker_a: service.main_breaker_a,
            busbar_rating_a: service.busbar_rating_a,
        }
    }
}

impl ElectricalServiceCheckpoint {
    /// Converts the record back to a validated [`ElectricalService`].
    ///
    /// # Errors
    ///
    /// [`HaresError::InvalidState`] naming the field and rule when the
    /// decoded values fail [`ElectricalService::validate`].
    pub fn to_service(&self) -> Result<ElectricalService, HaresError> {
        let service = ElectricalService {
            phase: self.phase,
            line_to_neutral_v: self.line_to_neutral_v,
            line_to_line_v: self.line_to_line_v,
            standard: self.standard,
            busbar_rule: self.busbar_rule,
            main_breaker_a: self.main_breaker_a,
            busbar_rating_a: self.busbar_rating_a,
        };
        service.validate()?;
        Ok(service)
    }
}

impl TryFrom<ElectricalServiceCheckpoint> for ElectricalService {
    type Error = HaresError;

    fn try_from(service: ElectricalServiceCheckpoint) -> Result<Self, Self::Error> {
        service.to_service()
    }
}

/// The environment grid view resolved at the checkpoint step: the
/// island-formed main bus voltage and energization fraction and every
/// declared sub-bus's island and energization state.
///
/// The grid frequency and per-unit voltage input are run inputs, not fields
/// of this record: a restore reads frequency from the dwelling it restores
/// into and reconciles the between-steps `latest_env.grid.voltage_pu` from
/// [`GridStateCheckpoint::was_utility_outage`] so the restored view agrees
/// with the checkpointed step. The nominal service topology and voltages are
/// live state carried separately by [`ElectricalCheckpoint`]'s `service`
/// field. The fields carried here are the step-resolved
/// outputs a between-steps bus read (the Python env dict's `grid_buses`, the
/// observation's per-bus energization) reads before the next step
/// re-resolves the grid.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridStateCheckpoint {
    /// The island-formed main bus voltage (pu) at the restored step, `None`
    /// when no source held the main bus.
    pub island_bus_voltage_pu: Option<f64>,
    /// Fraction of the restored step the main bus was energized.
    pub main_energized_fraction: f64,
    /// The declared sub-buses' state, ascending by bus id. Empty on a
    /// single-bus dwelling.
    pub sub_buses: Vec<SubBusGridState>,
}

impl Default for GridStateCheckpoint {
    /// A utility-up single-bus dwelling's view: the main bus fully
    /// energized, no island, no sub-buses.
    fn default() -> Self {
        Self {
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        }
    }
}

impl GridStateCheckpoint {
    /// True when the checkpointed step ran with the utility out.
    ///
    /// Every step's grid resolution leaves a utility-up step with
    /// `island_bus_voltage_pu == None` and `main_energized_fraction == 1.0`,
    /// and a utility-out step with either an island-formed
    /// `island_bus_voltage_pu == Some(_)` or a dead main bus
    /// (`main_energized_fraction == 0.0`). The predicate is therefore a
    /// lossless, order-independent read of the checkpointed step's outage
    /// state, so a restore can reconcile the run input's `voltage_pu` with
    /// the step it resumes without persisting an explicit outage flag.
    #[must_use]
    pub fn was_utility_outage(&self) -> bool {
        self.island_bus_voltage_pu.is_some() || self.main_energized_fraction < 1.0
    }
}

/// One bus's checkpointed electrical state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElectricalBusCheckpoint {
    pub bus_id: hares_types::BusId,
    pub net_active_w: f64,
    pub net_reactive_var: f64,
    pub switchover_unserved_energy_j: f64,
    /// The index of this bus's live island component in `island_components`.
    /// Bounds-checked against the saved component count on restore.
    pub component_idx: Option<usize>,
}

/// One island component's checkpointed imbalance (W).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElectricalIslandCheckpoint {
    pub island_unserved_w: f64,
    pub island_excess_w: f64,
}

/// The standalone runtime-sidecar postcard codec version used by process-level
/// bindings. Bump it when [`FleetDwellingRuntimeState`] or any nested serde
/// schema changes; the fleet snapshot's schema tripwire pins this version too.
pub const RUNTIME_STATE_VERSION: u32 = 2;

/// The snapshot-time runtime sidecar state of one dwelling, outside
/// [`DwellingCheckpoint`]: the fields a restore must bring back for a
/// restored home to step exactly as the saved run would, which the pinned
/// checkpoint schema deliberately does not carry.
///
/// These are external inputs the driving scenario applies (the grid
/// overrides and the price signal), the between-steps public views the
/// source last published (the grid, price and electrical summary), the
/// control and interest-filter shift registers, the warn-once latches, and
/// the replay blockers recorded so far. Capturing them here keeps the
/// checkpoint schema and its fingerprint untouched while making a
/// counterfactual twin bitwise equal to its source between steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetDwellingRuntimeState {
    /// The stored grid-voltage override (`set_grid_voltage`), or `None`
    /// for the declared service voltage.
    pub grid_voltage_override_pu: Option<f64>,
    /// The stored grid-frequency override (`set_frequency`), or `None`
    /// for the declared service frequency.
    pub grid_frequency_override_hz: Option<f64>,
    /// The stored price signal (`set_price_signal` / `update_price_signal`).
    pub price_signal: PriceSignal,
    /// Whether an explicit price application is pending for the next step
    /// (the applied-price marker the price pipeline consumes).
    pub price_signal_applied: bool,
    /// The grid view the source published at the snapshot boundary
    /// (`latest_env().grid`): the between-steps view a restore installs,
    /// distinct from the overrides above, which govern the next step.
    pub published_grid: GridState,
    /// The price view the source published at the snapshot boundary
    /// (`latest_env().price_signal`), distinct from the stored `price_signal`
    /// above and from the `prev_price_signal` interest shift register.
    pub published_price_signal: PriceSignal,
    /// The electrical summary the source published at the snapshot boundary
    /// (`latest_env().electrical`), which is the written run's prior-step
    /// solve rather than the checkpoint's `prior_electrical_summary` (that
    /// field is the summary one step ahead).
    pub published_electrical: ElectricalSummary,
    /// The queued control dispatches, in dispatch order: tier queues
    /// ascending, FIFO within each tier.
    pub pending_dispatch: Vec<DispatchRequest>,
    /// The step N-1 zone temperatures, ascending by zone id.
    pub prev_zone_temps: Vec<(ZoneId, f64)>,
    /// The step N-2 zone temperatures, ascending by zone id.
    pub prior_zone_temps: Vec<(ZoneId, f64)>,
    /// The previous step's price signal (the interest shift register).
    pub prev_price_signal: PriceSignal,
    /// The previous step's equipment operating modes, ascending by id.
    pub prev_equipment_modes: Vec<(EquipmentId, Option<OperatingMode>)>,
    /// The discarded-state-energy warn-once latch.
    pub warned_discarded_state: bool,
    /// The islanded unserved-load warn-once latch.
    pub island_unserved_warned: bool,
    /// The backed sub-buses already warned about for having no loads.
    pub warned_empty_backed_buses: Vec<BusId>,
    /// The observation-dispatch warn-once gates.
    pub observation_warn_once: ObservationWarnOnce,
    /// Why the run cannot be exported for exact replay, each category once
    /// in the order first seen.
    pub replay_blockers: Vec<ReplayBlocker>,
}

impl FleetDwellingRuntimeState {
    /// Conservative serialized size, in bytes, of this runtime sidecar's
    /// postcard encoding beside a checkpoint payload.
    #[must_use]
    pub fn postcard_payload_estimate(&self) -> usize {
        let mut estimate = SizeEstimate::new(256);
        for request in &self.pending_dispatch {
            let target_len = match &request.target {
                DispatchTarget::ByName(name) => name.len(),
                DispatchTarget::ByEndUse(_) => 24,
            };
            estimate = estimate.add(target_len.saturating_add(80));
        }
        estimate = estimate
            .add_count(
                self.prev_zone_temps
                    .len()
                    .saturating_add(self.prior_zone_temps.len())
                    .saturating_add(self.prev_equipment_modes.len())
                    .saturating_add(self.warned_empty_backed_buses.len()),
                16,
            )
            .add_count(self.replay_blockers.len(), 8);
        estimate.value()
    }

    /// Validates the grid overrides against their exact setter bounds, the
    /// stored and published price signals and published electrical summary
    /// for finite values, and the published grid for finite values with
    /// energization fractions in `[0, 1]`. Interest history must be finite,
    /// strictly ascending and unique so keyed shift registers restore without
    /// last-write-wins ambiguity. A decoded or hand-edited runtime state
    /// therefore cannot stage an out-of-band override or malformed view.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] naming the rejected field and its constraint.
    pub fn validate(&self) -> Result<(), HaresError> {
        if let Some(voltage_pu) = self.grid_voltage_override_pu
            && !crate::dwelling::valid_grid_voltage_override(voltage_pu)
        {
            return Err(HaresError::Dwelling(format!(
                "runtime state grid voltage override {voltage_pu} pu is not valid: exactly \
                 0.0 (a utility outage) or a finite value in [0.5, 1.5] pu is required"
            )));
        }
        if let Some(frequency_hz) = self.grid_frequency_override_hz
            && !crate::dwelling::valid_grid_frequency_override(frequency_hz)
        {
            return Err(HaresError::Dwelling(format!(
                "runtime state grid frequency override {frequency_hz} Hz is not valid: a \
                 finite value in [40, 80] Hz is required"
            )));
        }
        validate_price_signal(&self.price_signal, "price signal")?;
        validate_price_signal(&self.published_price_signal, "published price signal")?;
        validate_price_signal(&self.prev_price_signal, "previous price signal")?;
        validate_electrical_summary(&self.published_electrical)?;
        for (field, entries) in [
            ("prev_zone_temps", &self.prev_zone_temps),
            ("prior_zone_temps", &self.prior_zone_temps),
        ] {
            for &(zone, temperature_c) in entries {
                if !temperature_c.is_finite() {
                    return Err(HaresError::Dwelling(format!(
                        "runtime state {field} for zone {zone:?} is non-finite ({temperature_c})"
                    )));
                }
            }
            if entries.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
                return Err(HaresError::Dwelling(format!(
                    "runtime state {field} zone ids are not strictly ascending and unique"
                )));
            }
        }
        if self
            .prev_equipment_modes
            .windows(2)
            .any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(HaresError::Dwelling(
                "runtime state prev_equipment_modes equipment ids are not strictly ascending \
                 and unique"
                    .to_string(),
            ));
        }
        validate_published_grid(&self.published_grid)
    }
}

/// Rejects a non-finite price in any of a price signal's fields: the price
/// pipeline reads them as prices, so a NaN or infinity is corrupted state,
/// not a signal.
fn validate_price_signal(signal: &PriceSignal, label: &str) -> Result<(), HaresError> {
    for (field, value) in [
        ("electricity_price", signal.electricity_price),
        ("export_price", signal.export_price),
        ("ghg_intensity", signal.ghg_intensity),
    ] {
        if let Some(value) = value
            && !value.is_finite()
        {
            return Err(HaresError::Dwelling(format!(
                "runtime state {label} field '{field}' is non-finite ({value}): a finite \
                 price is required"
            )));
        }
    }
    Ok(())
}

/// Rejects a published electrical summary with any non-finite field: a
/// restore installs it verbatim as the between-steps `latest_env` view.
fn validate_electrical_summary(summary: &ElectricalSummary) -> Result<(), HaresError> {
    for (field, value) in [
        ("pv_generation_w", summary.pv_generation_w),
        ("base_load_w", summary.base_load_w),
        ("net_grid_w", summary.net_grid_w),
        ("battery_power_w", summary.battery_power_w),
        ("ev_power_w", summary.ev_power_w),
        ("actual_pv_w", summary.actual_pv_w),
    ] {
        if !value.is_finite() {
            return Err(HaresError::Dwelling(format!(
                "runtime state published electrical summary field '{field}' is non-finite \
                 ({value})"
            )));
        }
    }
    Ok(())
}

/// Rejects non-finite published-grid values and energization fractions
/// outside `[0, 1]`. A restore installs this view verbatim rather than
/// recomposing it from the next-step inputs.
fn validate_published_grid(grid: &GridState) -> Result<(), HaresError> {
    let finite = |field: &str, value: f64| -> Result<(), HaresError> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(HaresError::Dwelling(format!(
                "runtime state published grid {field} is non-finite ({value})"
            )))
        }
    };
    let fraction = |field: &str, value: f64| -> Result<(), HaresError> {
        finite(field, value)?;
        if (0.0..=1.0).contains(&value) {
            Ok(())
        } else {
            Err(HaresError::Dwelling(format!(
                "runtime state published grid {field} is outside [0, 1]: {value}"
            )))
        }
    };
    finite("voltage_pu", grid.voltage_pu)?;
    finite("frequency_hz", grid.frequency_hz)?;
    finite("nominal_frequency_hz", grid.nominal_frequency_hz)?;
    if let Some(voltage) = grid.island_bus_voltage_pu {
        finite("island_bus_voltage_pu", voltage)?;
    }
    fraction("main_energized_fraction", grid.main_energized_fraction)?;
    for (i, sub) in grid.sub_buses.iter().enumerate() {
        if let Some(voltage) = sub.island_bus_voltage_pu {
            finite(&format!("sub_buses[{i}].island_bus_voltage_pu"), voltage)?;
        }
        fraction(
            &format!("sub_buses[{i}].energized_fraction"),
            sub.energized_fraction,
        )?;
    }
    Ok(())
}

impl DwellingCheckpoint {
    /// Validates the actor-facing snapshot and electrical fields before JSON
    /// serialization, rejecting non-finite floats and invalid grid fractions:
    /// `env_equipment_telemetry` (channels and non-finite latches),
    /// `env_equipment_core` (flows, state, and performance floats), the
    /// runtime `occupancy_multiplier`, the metrics accumulators,
    /// `prior_electrical_summary`, `electrical` (the aggregate fields, every
    /// nested per-bus and per-island-component value, the resolved grid view,
    /// and the live service), `thermal.ground_domains` state temperatures,
    /// health totals, and closed billing summaries.
    ///
    /// JSON has no `NaN` or `Infinity` representation, so `serde_json` encodes
    /// non-finite floats as `null`, which fails strict `f64` deserialization on
    /// reload. The remaining nested checkpoint sections (`thermal`'s other
    /// vectors, `humidity_states`, `fluid_states`, and `reports`) rely on
    /// their step-time finite invariants and restore-time validators rather
    /// than being walked here.
    pub fn validate_for_json(&self) -> Result<(), HaresError> {
        let check_finite = |section: &str, value: f64| -> Result<(), HaresError> {
            if !value.is_finite() {
                return Err(HaresError::InvalidState(format!(
                    "checkpoint {section} has non-finite value {value}: \
                     JSON checkpoints require finite floats"
                )));
            }
            Ok(())
        };

        let check_fraction = |section: &str, value: f64| -> Result<(), HaresError> {
            check_finite(section, value)?;
            if !(0.0..=1.0).contains(&value) {
                return Err(HaresError::InvalidState(format!(
                    "checkpoint {section} has energization fraction {value} outside [0, 1]"
                )));
            }
            Ok(())
        };

        macro_rules! check_finite_lazy {
            ($value:expr, $($fmt:tt)*) => {{
                let value = $value;
                if !value.is_finite() {
                    check_finite(&format!($($fmt)*), value)?;
                }
            }};
        }

        macro_rules! check_fraction_lazy {
            ($value:expr, $($fmt:tt)*) => {{
                let value = $value;
                if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                    check_fraction(&format!($($fmt)*), value)?;
                }
            }};
        }

        for (owner, telemetry) in &self.env_equipment_telemetry {
            if let Some((key, value)) = telemetry.non_finite_latch() {
                return Err(HaresError::InvalidState(format!(
                    "checkpoint telemetry for '{owner}' has latched non-finite value {value} \
                     for key '{key}': JSON checkpoints cannot encode non-finite floats"
                )));
            }
            for (key, value) in telemetry.iter_all() {
                if !value.is_finite() {
                    return Err(HaresError::InvalidState(format!(
                        "checkpoint telemetry for '{owner}' has non-finite channel '{key}' \
                         (value {value}): JSON checkpoints require finite telemetry channels"
                    )));
                }
            }
        }

        for (id, core) in &self.env_equipment_core {
            let fields: [(&str, Option<f64>); 10] = [
                (
                    "flows.electric_w",
                    core.flows.electric_w.map(|power| power.signed_w()),
                ),
                ("flows.reactive_power_var", core.flows.reactive_power_var),
                ("flows.fuel_w", core.flows.fuel_w.map(|f| f.consumption_w)),
                ("flows.thermal_output_w", core.flows.thermal_output_w),
                ("flows.sensible_cooling_w", core.flows.sensible_cooling_w),
                ("flows.latent_cooling_w", core.flows.latent_cooling_w),
                ("state.soc", core.state.soc.map(|soc| soc.get())),
                ("state.setpoint_c", core.state.setpoint_c),
                ("performance.cop", core.performance.cop),
                ("performance.main_power_w", core.performance.main_power_w),
            ];
            for (field, value) in fields {
                if let Some(value) = value
                    && !value.is_finite()
                {
                    return Err(HaresError::InvalidState(format!(
                        "checkpoint core output for {id:?} has non-finite field '{field}' \
                         (value {value}): JSON checkpoints require finite floats"
                    )));
                }
            }
        }

        if let Some(metrics) = &self.metrics {
            metrics
                .validate_finite()
                .map_err(|err| HaresError::InvalidState(format!("checkpoint metrics: {err}")))?;
        }
        for (field, value) in [
            (
                "prior_electrical_summary.pv_generation_w",
                self.prior_electrical_summary.pv_generation_w,
            ),
            (
                "prior_electrical_summary.base_load_w",
                self.prior_electrical_summary.base_load_w,
            ),
            (
                "prior_electrical_summary.net_grid_w",
                self.prior_electrical_summary.net_grid_w,
            ),
            (
                "prior_electrical_summary.battery_power_w",
                self.prior_electrical_summary.battery_power_w,
            ),
            (
                "prior_electrical_summary.ev_power_w",
                self.prior_electrical_summary.ev_power_w,
            ),
            (
                "prior_electrical_summary.actual_pv_w",
                self.prior_electrical_summary.actual_pv_w,
            ),
        ] {
            check_finite(field, value)?;
        }
        check_finite("occupancy_multiplier", self.occupancy_multiplier)?;
        if self.occupancy_multiplier < 0.0 {
            return Err(HaresError::InvalidState(format!(
                "checkpoint occupancy_multiplier has negative value {}: \
                 must be finite and >= 0",
                self.occupancy_multiplier
            )));
        }
        check_finite("electrical.net_active_w", self.electrical.net_active_w)?;
        check_finite(
            "electrical.net_reactive_var",
            self.electrical.net_reactive_var,
        )?;
        check_finite(
            "electrical.island_unserved_w",
            self.electrical.island_unserved_w,
        )?;
        check_finite(
            "electrical.island_excess_w",
            self.electrical.island_excess_w,
        )?;
        check_finite(
            "electrical.switchover_unserved_energy_j",
            self.electrical.switchover_unserved_energy_j,
        )?;
        for (i, bus) in self.electrical.buses.iter().enumerate() {
            check_finite_lazy!(bus.net_active_w, "electrical.buses[{i}].net_active_w");
            check_finite_lazy!(
                bus.net_reactive_var,
                "electrical.buses[{i}].net_reactive_var"
            );
            check_finite_lazy!(
                bus.switchover_unserved_energy_j,
                "electrical.buses[{i}].switchover_unserved_energy_j"
            );
        }
        for (i, component) in self.electrical.island_components.iter().enumerate() {
            check_finite_lazy!(
                component.island_unserved_w,
                "electrical.island_components[{i}].island_unserved_w"
            );
            check_finite_lazy!(
                component.island_excess_w,
                "electrical.island_components[{i}].island_excess_w"
            );
        }
        self.electrical.service.to_service().map_err(|err| {
            HaresError::InvalidState(format!("checkpoint electrical.service: {err}"))
        })?;
        check_fraction(
            "electrical.grid.main_energized_fraction",
            self.electrical.grid.main_energized_fraction,
        )?;
        if let Some(voltage) = self.electrical.grid.island_bus_voltage_pu {
            check_finite("electrical.grid.island_bus_voltage_pu", voltage)?;
        }
        for (i, sub) in self.electrical.grid.sub_buses.iter().enumerate() {
            check_fraction_lazy!(
                sub.energized_fraction,
                "electrical.grid.sub_buses[{i}].energized_fraction"
            );
            if let Some(voltage) = sub.island_bus_voltage_pu {
                check_finite_lazy!(
                    voltage,
                    "electrical.grid.sub_buses[{i}].island_bus_voltage_pu"
                );
            }
        }
        check_finite(
            "health.discarded_state_energy_wh",
            self.health.discarded_state_energy_wh,
        )?;
        if let crate::health::WarmupOutcome::Ran {
            residuals: Some(residuals),
            ..
        } = &self.health.warmup
        {
            for (field, value) in [
                ("max_temperature_c", residuals.max_temperature_c),
                ("min_temperature_c", residuals.min_temperature_c),
                ("heating_load", residuals.heating_load),
                ("cooling_load", residuals.cooling_load),
            ] {
                check_finite_lazy!(value, "health.warmup.residuals.{field}");
            }
            for (zone_index, zone) in residuals.failing_zones.iter().enumerate() {
                for (field, value) in [
                    ("max_temperature_c", zone.max_temperature_c),
                    ("min_temperature_c", zone.min_temperature_c),
                    ("heating_load", zone.heating_load),
                    ("cooling_load", zone.cooling_load),
                ] {
                    check_finite_lazy!(
                        value,
                        "health.warmup.residuals.failing_zones[{zone_index}].{field}"
                    );
                }
            }
        }
        for (field, value) in [
            (
                "stored_delta_wh",
                self.health.energy_closure.system.stored_delta_wh,
            ),
            (
                "delivered_end_use_wh",
                self.health.energy_closure.system.delivered_end_use_wh,
            ),
            (
                "tolerance_gross_wh",
                self.health.energy_closure.system.tolerance_gross_wh,
            ),
            ("residual_wh", self.health.energy_closure.system.residual_wh),
        ] {
            check_finite_lazy!(value, "health.energy_closure.system.{field}");
        }
        for (index, zone) in self.health.energy_closure.zones.iter().enumerate() {
            check_finite_lazy!(
                zone.delivered_end_use_wh,
                "health.energy_closure.zones[{index}].delivered_end_use_wh"
            );
            check_finite_lazy!(
                zone.zone_air_stored_wh,
                "health.energy_closure.zones[{index}].zone_air_stored_wh"
            );
        }
        for (domain_index, domain) in self.thermal.ground_domains.iter().enumerate() {
            let cells = &domain.state.cell_temperatures_c;
            if !cells.iter().all(|value| value.is_finite()) {
                let (cell_index, value) = cells
                    .iter()
                    .enumerate()
                    .find_map(|(index, &value)| (!value.is_finite()).then_some((index, value)))
                    .expect("a non-finite cell temperature exists after the all() check");
                return check_finite(
                    &format!(
                        "thermal.ground_domains[{domain_index}].state.cell_temperatures_c\
                         [{cell_index}]"
                    ),
                    value,
                );
            }
            let pending = &domain.state.pending_interface_temperatures_c;
            if !pending.iter().all(|value| value.is_finite()) {
                let (face_index, value) = pending
                    .iter()
                    .enumerate()
                    .find_map(|(index, &value)| (!value.is_finite()).then_some((index, value)))
                    .expect(
                        "a non-finite pending interface temperature exists after the all() check",
                    );
                return check_finite(
                    &format!(
                        "thermal.ground_domains[{domain_index}].state\
                         .pending_interface_temperatures_c[{face_index}]"
                    ),
                    value,
                );
            }
        }
        for (index, summary) in self.billing_summaries.iter().enumerate() {
            for (field, value) in [
                ("energy_charge_usd", summary.energy_charge_usd),
                ("demand_charge_usd", summary.demand_charge_usd),
                ("fixed_charge_usd", summary.fixed_charge_usd),
                ("export_credit_usd", summary.export_credit_usd),
                ("net_bill_usd", summary.net_bill_usd),
                ("peak_demand_kw", summary.peak_demand_kw),
                ("total_import_kwh", summary.total_import_kwh),
                ("total_export_kwh", summary.total_export_kwh),
            ] {
                check_finite_lazy!(value, "billing_summaries[{index}].{field}");
            }
        }
        if let Some(tick) = &self.last_external_weather {
            tick.validate().map_err(|err| {
                HaresError::InvalidState(format!("checkpoint last_external_weather: {err}"))
            })?;
        }
        Ok(())
    }

    /// Minimum JSON initial capacity. The compact benchmark-shape `base.xml`
    /// conditioned-basement no-report checkpoint measures ~18.5 KiB with the
    /// multi-zone, weather-tick, window glass-node input, and interior-exchange
    /// fields, so this 19 KiB floor covers the base dwelling in one allocation
    /// while leaving only a small slack margin instead of over-reserving the
    /// retained fleet snapshot batches. Larger checkpoints use the tight
    /// payload-proportional tiers in
    /// [`Self::json_initial_capacity`].
    const CHECKPOINT_JSON_MIN_INITIAL_CAPACITY: usize = 19 * 1024;

    /// JSON capacity tier granularity above the floor. 512-byte steps keep
    /// larger checkpoints close to their payload while the one-step 512-byte
    /// allowance absorbs estimate underestimates across the decimal vector
    /// fields, so no fixture doubles.
    const CHECKPOINT_JSON_CAPACITY_TIER_STEP: usize = 512;
    const CHECKPOINT_JSON_CAPACITY_TIER_ALLOWANCE: usize = 512;

    /// Minimum postcard initial capacity. The compact `base.xml` checkpoint
    /// measures ~8.7 KiB, so this floor covers the base dwelling in one
    /// allocation. Larger checkpoints use the payload-proportional tier in
    /// [`Self::postcard_initial_capacity`].
    const CHECKPOINT_POSTCARD_MIN_INITIAL_CAPACITY: usize = 10 * 1024;

    /// Postcard capacity tier granularity above the floor. Representative OCHRE
    /// sample checkpoints range from ~5 KiB to ~28 KiB postcard, so 2 KiB steps
    /// track the payload without doubling.
    const CAPACITY_TIER_STEP: usize = 2 * 1024;

    /// Safety allowance added to the raw estimate before rounding to a tier,
    /// so small value-length or schema drift does not cross a tier boundary.
    const CAPACITY_TIER_ALLOWANCE: usize = 256;

    /// Initial JSON capacity for [`Self::to_json_bytes`], chosen from a
    /// conservative estimate of this checkpoint's variable payload sections
    /// (equipment telemetry, core outputs, state blobs, thermal vectors,
    /// ground domains, reports and warnings). No serialization pass is added:
    /// the estimate reads collection lengths and string/byte lengths already
    /// in memory, and arithmetic saturates rather than wrapping.
    fn json_initial_capacity(&self) -> usize {
        let estimate = self.estimated_json_len();
        if estimate <= Self::CHECKPOINT_JSON_MIN_INITIAL_CAPACITY {
            return Self::CHECKPOINT_JSON_MIN_INITIAL_CAPACITY;
        }
        estimate
            .saturating_add(Self::CHECKPOINT_JSON_CAPACITY_TIER_ALLOWANCE)
            .div_ceil(Self::CHECKPOINT_JSON_CAPACITY_TIER_STEP)
            .saturating_mul(Self::CHECKPOINT_JSON_CAPACITY_TIER_STEP)
            .max(Self::CHECKPOINT_JSON_MIN_INITIAL_CAPACITY)
    }

    /// Initial postcard capacity for a payload carrying this checkpoint beside
    /// `extra_bytes` of adjoining fields (for example a fleet snapshot's
    /// runtime sidecar), rounded to the same payload-proportional tier as
    /// [`Self::to_postcard_payload`].
    #[must_use]
    pub fn postcard_initial_capacity(&self, extra_bytes: usize) -> usize {
        capacity_for_estimate(
            self.estimated_postcard_len().saturating_add(extra_bytes),
            Self::CHECKPOINT_POSTCARD_MIN_INITIAL_CAPACITY,
        )
    }

    /// Conservative serialized JSON length, summed section by section from
    /// the checkpoint's variable payload.
    fn estimated_json_len(&self) -> usize {
        let mut estimate = SizeEstimate::new(480);
        for (name, telemetry) in &self.env_equipment_telemetry {
            estimate = estimate.add(name.len().saturating_add(6));
            for key in telemetry.keys() {
                estimate = estimate.add(key.len().saturating_add(13));
            }
        }
        estimate = estimate.add_count(self.env_equipment_core.len(), 288);
        for entry in &self.equipment_states {
            estimate = estimate
                .add(entry.name.len().saturating_add(67))
                .add(byte_array_json_len(&entry.blob));
        }
        if self.thermal.ground_domains.is_empty() {
            estimate = estimate.add(2);
        } else {
            for domain in &self.thermal.ground_domains {
                let cells =
                    base64_padded_len(domain.state.cell_temperatures_c.len().saturating_mul(8));
                let pending = base64_padded_len(
                    domain
                        .state
                        .pending_interface_temperatures_c
                        .len()
                        .saturating_mul(8),
                );
                estimate = estimate
                    .add(104)
                    .add_count(domain.faces.len(), 8)
                    .add(cells)
                    .add(pending);
            }
        }
        let last_mixing = self
            .thermal
            .last_mixing
            .iter()
            .fold(0usize, |total, record| {
                total.saturating_add(record.connection_id.len().saturating_add(260))
            });
        estimate = estimate.add(
            thermal_scalar_element_count(&self.thermal)
                .saturating_mul(17)
                .saturating_add(self.thermal.last_coupling.len().saturating_mul(80))
                .saturating_add(last_mixing)
                .saturating_add(
                    self.thermal
                        .zone_ventilation_flow_m3_s
                        .len()
                        .saturating_mul(48),
                )
                .saturating_add(
                    self.thermal
                        .ideal_capacity_failure_counts
                        .len()
                        .saturating_mul(40),
                )
                .saturating_add(380),
        );
        estimate = estimate
            .add_count(self.humidity_states.len(), 26)
            .add(2)
            .add_count(self.fluid_states.len(), 9);
        if self.actor_states.is_empty() {
            estimate = estimate.add(2);
        } else {
            for actor in &self.actor_states {
                estimate = estimate
                    .add(actor.name.len().saturating_add(60))
                    .add(byte_array_json_len(&actor.blob));
            }
        }
        estimate = estimate.add(160);
        estimate = estimate.add(match &self.tariff_state {
            None => 4,
            Some(bytes) => byte_array_json_len(bytes),
        });
        if self.billing_summaries.is_empty() {
            estimate = estimate.add(2);
        } else {
            for summary in &self.billing_summaries {
                estimate = estimate.add(summary.zone.len().saturating_add(330));
            }
        }
        estimate = estimate.add(match &self.metrics {
            None => 4,
            Some(metrics) => {
                let columns = metrics
                    .plan
                    .end_use_columns
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(30))
                    });
                let energy = metrics
                    .accumulators
                    .energy_by_end_use
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(30))
                    });
                let peaks = metrics
                    .accumulators
                    .peak_by_end_use
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(35))
                    });
                let ring = metrics
                    .accumulators
                    .rolling_peak
                    .buffer
                    .len()
                    .saturating_mul(16);
                let zone_inputs = metrics.plan.zone_inputs.iter().fold(0usize, |total, zone| {
                    total.saturating_add(
                        zone.zone_key
                            .len()
                            .saturating_add(zone.display_name.len())
                            .saturating_add(1280),
                    )
                });
                let zone_accumulators = metrics.accumulators.zone_accumulators.iter().fold(
                    0usize,
                    |total, accumulator| {
                        total.saturating_add(accumulator.zone_key.len().saturating_add(1600))
                    },
                );
                1300usize
                    .saturating_add(columns)
                    .saturating_add(energy)
                    .saturating_add(peaks)
                    .saturating_add(ring)
                    .saturating_add(zone_inputs)
                    .saturating_add(zone_accumulators)
            }
        });
        if self.reports.is_empty() {
            estimate = estimate.add(2);
        } else {
            for report in &self.reports {
                let rows = &report.rows;
                estimate = estimate.add(
                    rows.timestamps
                        .len()
                        .saturating_mul(16)
                        .saturating_add(rows.values.len().saturating_mul(15))
                        .saturating_add(rows.valid.len().saturating_mul(6))
                        .saturating_add(report.name.len())
                        .saturating_add(165),
                );
            }
        }
        let warmup_failing_zone_bytes = match &self.health.warmup {
            crate::health::WarmupOutcome::Ran {
                residuals: Some(residuals),
                ..
            } => residuals.failing_zones.iter().fold(0usize, |total, zone| {
                total.saturating_add(
                    224usize.saturating_add(zone.failed_checks.len().saturating_mul(20)),
                )
            }),
            _ => 0,
        };
        estimate = estimate
            .add(
                self.health
                    .energy_closure
                    .zones
                    .len()
                    .saturating_mul(40)
                    .saturating_add(640),
            )
            .add(warmup_failing_zone_bytes)
            .add(
                self.electrical
                    .buses
                    .len()
                    .saturating_mul(100)
                    .saturating_add(self.electrical.island_components.len().saturating_mul(60))
                    .saturating_add(self.electrical.grid.sub_buses.len().saturating_mul(80))
                    .saturating_add(480),
            );
        let warnings = self
            .warnings
            .run_record
            .iter()
            .chain(self.warnings.pending.iter())
            .fold(0usize, |total, warning| {
                total.saturating_add(
                    warning
                        .source
                        .len()
                        .saturating_add(warning.message.len())
                        .saturating_add(45),
                )
            });
        // A populated tick, its JSON field name, and the longest round-trip
        // float representations fit within this fixed allowance. The `None`
        // tag is covered by the fixed-section allowance below.
        estimate = estimate.add(if self.last_external_weather.is_some() {
            512
        } else {
            0
        });
        estimate.value().saturating_add(80).saturating_add(warnings)
    }

    /// Conservative serialized postcard length, summed section by section from
    /// the checkpoint's variable payload.
    fn estimated_postcard_len(&self) -> usize {
        let mut estimate = SizeEstimate::new(64);
        let mut telemetry = SizeEstimate::new(1);
        for (name, channels) in &self.env_equipment_telemetry {
            telemetry = telemetry.add(name.len().saturating_add(3));
            for key in channels.keys() {
                telemetry = telemetry.add(key.len().saturating_add(9));
            }
        }
        estimate = estimate.add(telemetry.value());
        estimate = estimate.add_count(self.env_equipment_core.len(), 36);
        for entry in &self.equipment_states {
            estimate = estimate.add(
                entry
                    .name
                    .len()
                    .saturating_add(5)
                    .saturating_add(entry.blob.len()),
            );
        }
        let thermal = &self.thermal;
        if thermal.ground_domains.is_empty() {
            estimate = estimate.add(1);
        } else {
            for domain in &thermal.ground_domains {
                let cells = domain.state.cell_temperatures_c.len();
                let pending = domain.state.pending_interface_temperatures_c.len();
                estimate = estimate.add(
                    cells
                        .saturating_add(pending)
                        .saturating_mul(8)
                        .saturating_add(1)
                        .saturating_add(postcard_varint_len(cells))
                        .saturating_add(1)
                        .saturating_add(domain.faces.len())
                        .saturating_add(postcard_varint_len(pending)),
                );
            }
            estimate = estimate.add(1);
        }
        let last_mixing = thermal.last_mixing.iter().fold(0usize, |total, record| {
            total.saturating_add(record.connection_id.len().saturating_add(64))
        });
        estimate = estimate.add(
            thermal_scalar_element_count(thermal)
                .saturating_mul(8)
                .saturating_add(thermal.last_coupling.len().saturating_mul(18))
                .saturating_add(last_mixing)
                .saturating_add(thermal.zone_ventilation_flow_m3_s.len().saturating_mul(20))
                .saturating_add(
                    thermal
                        .ideal_capacity_failure_counts
                        .len()
                        .saturating_mul(20),
                )
                .saturating_add(64),
        );
        estimate = estimate
            .add(1)
            .add_count(self.humidity_states.len(), 9)
            .add(1)
            .add_count(self.fluid_states.len(), 8);
        if self.actor_states.is_empty() {
            estimate = estimate.add(1);
        } else {
            estimate = estimate.add(1);
            for actor in &self.actor_states {
                estimate = estimate.add(
                    actor
                        .name
                        .len()
                        .saturating_add(8)
                        .saturating_add(actor.blob.len()),
                );
            }
        }
        estimate = estimate.add(64);
        estimate = estimate.add(match &self.tariff_state {
            None => 1,
            Some(bytes) => bytes.len().saturating_add(4),
        });
        if self.billing_summaries.is_empty() {
            estimate = estimate.add(1);
        } else {
            estimate = estimate.add(1);
            for summary in &self.billing_summaries {
                estimate = estimate.add(summary.zone.len().saturating_add(150));
            }
        }
        estimate = estimate.add(match &self.metrics {
            None => 1,
            Some(metrics) => {
                let columns = metrics
                    .plan
                    .end_use_columns
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(12))
                    });
                let energy = metrics
                    .accumulators
                    .energy_by_end_use
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(10))
                    });
                let peaks = metrics
                    .accumulators
                    .peak_by_end_use
                    .iter()
                    .fold(0usize, |total, (name, _)| {
                        total.saturating_add(name.len().saturating_add(11))
                    });
                let ring = metrics
                    .accumulators
                    .rolling_peak
                    .buffer
                    .len()
                    .saturating_mul(8);
                let zone_inputs = metrics.plan.zone_inputs.iter().fold(0usize, |total, zone| {
                    total.saturating_add(
                        zone.zone_key
                            .len()
                            .saturating_add(zone.display_name.len())
                            .saturating_add(360),
                    )
                });
                let zone_accumulators = metrics.accumulators.zone_accumulators.iter().fold(
                    0usize,
                    |total, accumulator| {
                        total.saturating_add(accumulator.zone_key.len().saturating_add(300))
                    },
                );
                200usize
                    .saturating_add(columns)
                    .saturating_add(energy)
                    .saturating_add(peaks)
                    .saturating_add(ring)
                    .saturating_add(zone_inputs)
                    .saturating_add(zone_accumulators)
            }
        });
        if self.reports.is_empty() {
            estimate = estimate.add(1);
        } else {
            estimate = estimate.add(1);
            for report in &self.reports {
                let rows = &report.rows;
                estimate = estimate.add(
                    rows.timestamps
                        .len()
                        .saturating_mul(8)
                        .saturating_add(rows.values.len().saturating_mul(8))
                        .saturating_add(rows.valid.len())
                        .saturating_add(report.name.len())
                        .saturating_add(40),
                );
            }
        }
        let warmup_failing_zone_bytes = match &self.health.warmup {
            crate::health::WarmupOutcome::Ran {
                residuals: Some(residuals),
                ..
            } => residuals.failing_zones.iter().fold(0usize, |total, zone| {
                total.saturating_add(
                    64usize.saturating_add(zone.failed_checks.len().saturating_mul(2)),
                )
            }),
            _ => 0,
        };
        estimate = estimate
            .add(
                self.health
                    .energy_closure
                    .zones
                    .len()
                    .saturating_mul(20)
                    .saturating_add(100),
            )
            .add(warmup_failing_zone_bytes)
            .add(
                self.electrical
                    .buses
                    .len()
                    .saturating_mul(24)
                    .saturating_add(self.electrical.island_components.len().saturating_mul(16))
                    .saturating_add(self.electrical.grid.sub_buses.len().saturating_mul(8))
                    .saturating_add(80),
            );
        let warnings = self
            .warnings
            .run_record
            .iter()
            .chain(self.warnings.pending.iter())
            .fold(0usize, |total, warning| {
                total.saturating_add(
                    warning
                        .source
                        .len()
                        .saturating_add(warning.message.len())
                        .saturating_add(14),
                )
            });
        // Postcard carries a populated tick in 93 bytes: one option tag, one
        // i64 timestamp, six required f64 fields, and four optional f64
        // fields with their tags. Round up to the same small fixed allowance.
        estimate = estimate.add(if self.last_external_weather.is_some() {
            96
        } else {
            0
        });
        estimate.value().saturating_add(8).saturating_add(warnings)
    }

    /// Validates the JSON-checked checkpoint sections (see
    /// [`Self::validate_for_json`]) and serializes the checkpoint to JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, HaresError> {
        self.validate_for_json()?;
        let mut bytes = Vec::with_capacity(self.json_initial_capacity());
        serde_json::to_writer(&mut bytes, self)
            .map_err(|err| HaresError::Io(format!("checkpoint serialize failed: {err}")))?;
        Ok(bytes)
    }

    /// Persist checkpoint atomically with SHA-256 integrity checksum.
    pub fn save(&self, path: &Path) -> Result<(), HaresError> {
        self.save_with_codec(path, CheckpointCodec::Json)
    }

    /// Serializes the checkpoint to its lossless `postcard` payload, after
    /// the same finite-value validation the JSON path runs.
    ///
    /// `postcard` encodes `f64` as its IEEE bits, so signed zero and every
    /// other float bit round-trips exactly; the validation keeps the two
    /// codecs' acceptance in step rather than letting the binary path admit
    /// a non-finite section the JSON path would refuse.
    ///
    /// # Errors
    ///
    /// [`HaresError::InvalidState`] when [`Self::validate_for_json`]
    /// refuses a section, and [`HaresError::Io`] when encoding fails.
    pub fn to_postcard_payload(&self) -> Result<Vec<u8>, HaresError> {
        self.validate_for_json()?;
        postcard::to_extend(self, Vec::with_capacity(self.postcard_initial_capacity(0)))
            .map_err(|err| HaresError::Io(format!("checkpoint postcard encode failed: {err}")))
    }

    /// Deserializes a checkpoint from its `postcard` payload, gating on
    /// `format_version` and the finite-value invariants before returning.
    ///
    /// Trailing bytes are a typed refusal: a payload longer than its one
    /// checkpoint is a framing error, not a checkpoint to read partially.
    ///
    /// # Errors
    ///
    /// [`HaresError::Io`] on a decode failure, trailing bytes, or a format
    /// version that is not this build's, and [`HaresError::InvalidState`]
    /// when a decoded section fails [`Self::validate_for_json`].
    pub fn from_postcard_payload(bytes: &[u8]) -> Result<Self, HaresError> {
        let (checkpoint, remaining) = postcard::take_from_bytes::<Self>(bytes)
            .map_err(|err| HaresError::Io(format!("checkpoint postcard decode failed: {err}")))?;
        if !remaining.is_empty() {
            return Err(HaresError::Io(format!(
                "checkpoint postcard decode left {} trailing bytes: the payload must hold \
                 exactly one checkpoint",
                remaining.len()
            )));
        }
        if checkpoint.format_version != CHECKPOINT_VERSION {
            return Err(HaresError::Io(format!(
                "checkpoint version mismatch: file={}, expected={}",
                checkpoint.format_version, CHECKPOINT_VERSION
            )));
        }
        checkpoint.validate_for_json()?;
        Ok(checkpoint)
    }

    /// Deserialize a checkpoint from JSON bytes, gating on `format_version`
    /// and the same content invariants as [`Self::from_postcard_payload`].
    ///
    /// The document is parsed directly into `Self` first so the common
    /// valid-restore path scans the payload once. When that parse fails, a
    /// lightweight `FormatProbe` distinguishes an older build's
    /// incompatible schema (e.g. pre-v7 tuple-shaped `actor_states`) from a
    /// current-schema parse failure: for such a file the actionable error is
    /// the version mismatch naming both versions, not a parse failure naming
    /// a field the reader cannot act on. The JSON deserialisation paths and
    /// the auto-detecting decode's JSON branch route here so the gate has
    /// one home.
    pub fn deserialize_gated(json_bytes: &[u8]) -> Result<Self, HaresError> {
        #[derive(Deserialize)]
        struct FormatProbe {
            format_version: u32,
        }
        match serde_json::from_slice::<Self>(json_bytes) {
            Ok(checkpoint) => {
                if checkpoint.format_version != CHECKPOINT_VERSION {
                    return Err(HaresError::Io(format!(
                        "checkpoint version mismatch: file={}, expected={}",
                        checkpoint.format_version, CHECKPOINT_VERSION
                    )));
                }
                checkpoint.validate_for_json()?;
                Ok(checkpoint)
            }
            Err(parse_err) => match serde_json::from_slice::<FormatProbe>(json_bytes) {
                Ok(probe) if probe.format_version != CHECKPOINT_VERSION => {
                    Err(HaresError::Io(format!(
                        "checkpoint version mismatch: file={}, expected={}",
                        probe.format_version, CHECKPOINT_VERSION
                    )))
                }
                _ => Err(HaresError::Io(format!(
                    "checkpoint parse failed: {parse_err}"
                ))),
            },
        }
    }

    /// Load checkpoint from disk, verifying SHA-256 integrity before
    /// auto-detecting the JSON or framed binary payload.
    pub fn load(path: &Path) -> Result<Self, HaresError> {
        let file_bytes = fs::read(path)
            .map_err(|err| HaresError::Io(format!("checkpoint read failed: {err}")))?;

        let payload = checksum::verify_sha256(&file_bytes).map_err(|msg| {
            #[cfg(feature = "observe")]
            tracing::info!(
                checkpoint_path = %path.display(),
                sha256_pass = false,
                "checkpoint integrity check FAILED: {msg}",
            );
            HaresError::Io(format!("checkpoint file '{}' {msg}", path.display()))
        })?;

        #[cfg(feature = "observe")]
        tracing::info!(
            checkpoint_path = %path.display(),
            sha256_pass = true,
            "checkpoint integrity check passed",
        );

        Self::from_bytes_auto(payload)
    }
}

/// Checked accumulator for serialized-size estimates: every addition and
/// multiplication saturates instead of wrapping, so a huge checkpoint requests
/// the largest representable capacity rather than a tiny one.
#[derive(Clone, Copy)]
struct SizeEstimate(usize);

impl SizeEstimate {
    fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    fn add(self, bytes: usize) -> Self {
        Self(self.0.saturating_add(bytes))
    }

    fn add_count(self, count: usize, per_item: usize) -> Self {
        self.add(count.saturating_mul(per_item))
    }

    fn value(self) -> usize {
        self.0
    }
}

/// Rounds a payload estimate into its capacity tier: the floor covers the
/// compact base dwelling, and larger estimates grow in fixed steps with a
/// small allowance so value-length or schema drift stays in the same tier.
fn capacity_for_estimate(estimate: usize, floor: usize) -> usize {
    let with_allowance = estimate.saturating_add(DwellingCheckpoint::CAPACITY_TIER_ALLOWANCE);
    if with_allowance <= floor {
        floor
    } else {
        with_allowance
            .div_ceil(DwellingCheckpoint::CAPACITY_TIER_STEP)
            .saturating_mul(DwellingCheckpoint::CAPACITY_TIER_STEP)
            .max(floor)
    }
}

/// Number of scalar temperature/capacity values across the thermal snapshot's
/// decimal JSON vectors, excluding the structured column couplings.
fn thermal_scalar_element_count(thermal: &ThermalSnapshot) -> usize {
    let nested = thermal
        .interior_surface_temps
        .iter()
        .chain(thermal.interior_surface_prev_temps.iter())
        .fold(0usize, |total, row| total.saturating_add(row.len()));
    [
        thermal.x.len(),
        thermal.last_u.len(),
        thermal.floor_buoyancy_pre_u.len(),
        thermal.lwr_t_prev_c.len(),
        nested,
        thermal.non_hvac_zone_input_w.len(),
        thermal.non_port_zone_input_w.len(),
        thermal.non_hvac_port_input_w.len(),
        thermal.late_non_hvac_port_input_delta.len(),
        thermal.last_good_capacity_w.len(),
    ]
    .into_iter()
    .fold(0usize, |total, count| total.saturating_add(count))
}

/// Decimal digit count of each byte value when serialized as a JSON integer.
const DECIMAL_DIGIT_COUNTS: [u8; 256] = {
    let mut counts = [1u8; 256];
    let mut byte = 10;
    while byte < 100 {
        counts[byte] = 2;
        byte += 1;
    }
    let mut byte = 100;
    while byte < 256 {
        counts[byte] = 3;
        byte += 1;
    }
    counts
};

/// JSON length of a `Vec<u8>` serialized as a decimal integer array.
fn byte_array_json_len(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 2;
    }
    let digits = bytes.iter().fold(0usize, |total, &byte| {
        total.saturating_add(usize::from(DECIMAL_DIGIT_COUNTS[usize::from(byte)]))
    });
    bytes.len().saturating_add(digits).saturating_add(1)
}

/// Padded standard-base64 length of `byte_len` bytes.
fn base64_padded_len(byte_len: usize) -> usize {
    if byte_len == 0 {
        0
    } else {
        byte_len.div_ceil(3).saturating_mul(4)
    }
}

/// Postcard's unsigned-varint length prefix.
fn postcard_varint_len(mut value: usize) -> usize {
    let mut bytes = 1;
    while value >= 0x80 {
        value >>= 7;
        bytes += 1;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        ActorStateCheckpoint, CHECKPOINT_VERSION, CheckpointCodec, DwellingCheckpoint,
        ElectricalCheckpoint, ElectricalServiceCheckpoint, EquipmentStateCheckpoint,
        FleetDwellingRuntimeState, GridStateCheckpoint, ObservationWarnOnce, PhysicsProfile,
        PriceSignal, ReportSection,
    };
    use hares_envelope::{THERMAL_SNAPSHOT_SCHEMA_VERSION, ThermalSnapshot};
    use hares_types::{BusId, ElectricalSummary, GridState, SubBusGridState, ZoneId};

    fn empty_thermal() -> ThermalSnapshot {
        ThermalSnapshot {
            schema_version: THERMAL_SNAPSHOT_SCHEMA_VERSION,
            x: vec![],
            last_u: vec![],
            floor_buoyancy_pre_u: vec![],
            lwr_t_prev_c: vec![],
            interior_surface_temps: vec![],
            interior_surface_prev_temps: vec![],
            last_coupling: vec![],
            last_diag_coupling: None,
            active_flow_model: None,
            ventilation_balanced: false,
            ventilation_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
            sensible_recovery_efficiency: 0.0,
            latent_recovery_efficiency: 0.0,
            ventilation_flow_m3_s: 0.0,
            zone_ventilation_flow_m3_s: vec![],
            ideal_capacity_failure_counts: vec![],
            last_good_capacity_w: vec![],
            non_hvac_zone_input_w: vec![],
            non_port_zone_input_w: vec![],
            non_hvac_port_input_w: vec![],
            late_non_hvac_port_input_delta: vec![],
            input_phase: hares_envelope::ThermalInputPhase::Unprepared,
            natural_ventilation_open_fraction_override: None,
            ground_domains: vec![],
            last_mixing: vec![],
        }
    }

    fn checkpoint_path() -> (tempfile::TempDir, std::path::PathBuf) {
        crate::temp_file::temp_file("checkpoint.json")
    }

    fn service_checkpoint() -> ElectricalServiceCheckpoint {
        ElectricalServiceCheckpoint::from(hares_types::ElectricalService {
            main_breaker_a: Some(100),
            busbar_rating_a: Some(125),
            ..hares_types::ElectricalService::iec_three_phase_400v()
        })
    }

    /// A checkpoint with every field holding a distinct, non-default value.
    fn populated_checkpoint() -> DwellingCheckpoint {
        DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 7,
            physics_profile: PhysicsProfile::Fast,
            timestep_index: 12,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![EquipmentStateCheckpoint {
                name: "EV".into(),
                equipment_id: 3,
                consecutive_step_failures: 1,
                blob: vec![1, 2, 3],
            }],
            rng_state: [42; 32],
            thermal: ThermalSnapshot {
                schema_version: THERMAL_SNAPSHOT_SCHEMA_VERSION,
                x: vec![1.0, 2.0],
                last_u: vec![0.1],
                floor_buoyancy_pre_u: vec![0.2],
                lwr_t_prev_c: vec![15.0, 18.0],
                interior_surface_temps: vec![vec![20.0, 21.0], vec![22.0]],
                interior_surface_prev_temps: vec![vec![19.5, 20.5], vec![21.5]],
                last_coupling: vec![
                    hares_envelope::ColumnCoupling {
                        state_idx: 0,
                        input_col: 0,
                        conductance_w_k: 0.25,
                        driving_temp_c: 3.5,
                    },
                    hares_envelope::ColumnCoupling {
                        state_idx: 1,
                        input_col: 1,
                        conductance_w_k: 0.0,
                        driving_temp_c: -1.25,
                    },
                ],
                last_diag_coupling: Some(vec![(0, 0.5, 1.25), (1, 0.0, -0.5)]),
                active_flow_model: Some(1),
                ventilation_balanced: true,
                ventilation_direction:
                    hares_physics::duct_model::MechanicalVentilationDirection::Supply,
                sensible_recovery_efficiency: 0.34,
                latent_recovery_efficiency: 0.12,
                ventilation_flow_m3_s: 0.0175,
                zone_ventilation_flow_m3_s: vec![(ZoneId(1), 0.015625), (ZoneId(2), 0.0625)],
                ideal_capacity_failure_counts: vec![(ZoneId(1), 2)],
                last_good_capacity_w: vec![(ZoneId(1), 5537.98)],
                non_hvac_zone_input_w: vec![(ZoneId(1), 412.5)],
                non_port_zone_input_w: vec![(ZoneId(1), 287.25)],
                non_hvac_port_input_w: vec![512.5],
                late_non_hvac_port_input_delta: vec![37.25],
                input_phase: hares_envelope::ThermalInputPhase::Integrated,
                natural_ventilation_open_fraction_override: Some(0.4),
                ground_domains: vec![],
                last_mixing: vec![],
            },
            humidity_states: vec![(ZoneId(1), 0.005)],
            fluid_states: vec![1.0, 2.0, 3.0],
            rng_stream: 3,
            rng_word_pos: 8,
            actor_states: vec![ActorStateCheckpoint {
                name: "test_actor".into(),
                schema_version: 1,
                blob: vec![1, 2, 3],
            }],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: vec![hares_tariff::BillingPeriodSummarySnapshot {
                zone: "America/Denver".into(),
                period_start: hares_tariff::LocalInstant {
                    wall_clock: "2023-01-25T00:00:00".into(),
                    offset_seconds: -25200,
                },
                period_end: hares_tariff::LocalInstant {
                    wall_clock: "2023-02-01T00:00:00".into(),
                    offset_seconds: -25200,
                },
                energy_charge_usd: 12.345_678_9,
                demand_charge_usd: 3.5,
                fixed_charge_usd: 10.0,
                export_credit_usd: 1.25,
                net_bill_usd: 24.595_678_9,
                peak_demand_kw: 4.75,
                total_import_kwh: 103.25,
                total_export_kwh: 21.5,
            }],
            metrics: Some(hares_output::MetricsSnapshot {
                time_res_secs: 900,
                plan: hares_output::MetricsPlanSnapshot {
                    total_electric_power_slot: 0,
                    total_gas_power_slot: Some(1),
                    grid_power_slot: 0,
                    pv_power_slot: None,
                    end_use_columns: vec![("HVAC".to_string(), 2)],
                    setpoints: None,
                    window_solar_w_slot: None,
                    infiltration_w_slot: None,
                    interior_lwr_w_slot: None,
                    internal_gains_w_slot: None,
                    opaque_conduction_w_slot: None,
                    window_conduction_w_slot: None,
                    internal_mass_w_slot: None,
                    forced_ventilation_w_slot: None,
                    natural_ventilation_w_slot: None,
                    duct_loss_w_slot: None,
                    hvac_heating_delivered_w_slot: None,
                    hvac_cooling_delivered_w_slot: None,
                    hvac_heating_kw_slot: Some(2),
                    hvac_cooling_kw_slot: None,
                    battery_kw_slot: None,
                    zone_inputs: Vec::new(),
                },
                accumulators: hares_output::MetricsAccumulatorsSnapshot {
                    total_electric_energy_j: 14.829_037_328_432_975,
                    total_gas_energy_j: 3.25,
                    total_consumption_j: 15.1,
                    total_pv_generation_j_abs: 2.5,
                    peak_import_w: 4.25,
                    peak_export_w: 1.75,
                    energy_by_end_use: BTreeMap::from([("HVAC".to_string(), 9.875)]),
                    peak_by_end_use: BTreeMap::from([
                        ("HVAC".to_string(), Some(4.25)),
                        ("Idle".to_string(), None),
                    ]),
                    comfort_step_count: 10.0,
                    unmet_step_count: 2.0,
                    rolling_peak: hares_output::MetricsRollingPeakSnapshot {
                        buffer: vec![1.0, 2.0, 3.0, 4.0],
                        head: 2,
                        count: 4,
                        peak_15min_w: 3.5,
                        peak_30min_w: 3.75,
                        peak_60min_w: 4.0,
                    },
                    envelope_window_solar_j: 1.5,
                    envelope_opaque_conduction_j: 2.5,
                    envelope_window_conduction_j: 3.5,
                    envelope_internal_mass_j: 4.5,
                    envelope_interior_lwr_j: 5.5,
                    envelope_infiltration_j: 6.5,
                    envelope_ventilation_j: 7.5,
                    envelope_hvac_heating_j: 8.5,
                    envelope_hvac_cooling_j: 9.5,
                    envelope_internal_gains_j: 10.5,
                    envelope_duct_loss_j: 11.5,
                    hvac_heating_electric_j: 12.5,
                    hvac_cooling_electric_j: 13.5,
                    hvac_heating_active_steps: 48,
                    hvac_cooling_active_steps: 12,
                    battery_energy_in_j: 14.5,
                    battery_energy_out_j: 15.5,
                    total_row_count: 96,
                    setpoint_partial_row_count: 3,
                    saw_setpoint_value: true,
                    nan_step_count: 1,
                    zone_accumulators: Vec::new(),
                },
            }),
            reports: vec![ReportSection {
                name: "frame".into(),
                rows: hares_output::ReportRowsSnapshot {
                    timestamps: vec![1_000, 2_000, 3_000, 4_000],
                    values: vec![1.5, -0.25, 2.5, -0.5, 3.5, 0.75, 4.5, -1.0],
                    valid: vec![true, true, true, true, true, false, true, false],
                    buffered_rows: 1,
                    batches_built: 3,
                    chunk_size: 4,
                },
            }],
            electrical: ElectricalCheckpoint {
                net_active_w: 4_250.5,
                net_reactive_var: -12.25,
                island_unserved_w: 850.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint {
                    island_bus_voltage_pu: Some(1.0),
                    main_energized_fraction: 0.75,
                    sub_buses: vec![SubBusGridState::islanded(BusId(1), 1.0)],
                },
                service: service_checkpoint(),
            },
            health: crate::health::RunHealth {
                port_rollbacks: 1,
                rejected_control_signals: 2,
                clamped_actions: 3,
                curve_index_clamps: 4,
                fluid_payload_absences: 5,
                evicted_actors: 6,
                cross_tier_deadband_events: 7,
                ideal_capacity_unsolved_steps: 1,
                discarded_state_energy_wh: 0.0,
                warmup: crate::health::WarmupOutcome::Disabled,
                energy_closure: crate::health::EnergyClosureReport {
                    system: crate::health::ClosureRow {
                        stored_delta_wh: 500.0,
                        delivered_end_use_wh: 1250.0,
                        tolerance_gross_wh: 2000.0,
                        residual_wh: 2.5e-9,
                    },
                    zones: vec![crate::health::ZoneClosureRow {
                        zone: hares_types::ZoneId(1),
                        delivered_end_use_wh: 1250.0,
                        zone_air_stored_wh: 400.0,
                    }],
                },
            },
            warnings: crate::dwelling::WarningLogSnapshot {
                run_record: vec![hares_types::Warning::new("test", "recorded warning")],
                run_record_dropped: 7,
                pending: vec![hares_types::Warning::new("test", "pending warning")],
                pending_dropped: 8,
            },
            occupancy_multiplier: 0.75,
            last_external_weather: Some(
                hares_input::WeatherTick::new(1_700_000_000, 12.5, 0.4, 320.0, 410.0, 85.0, 3.2)
                    .with_pressure_kpa(98.75)
                    .with_dew_point_c(-1.25)
                    .with_sky_temp_c(-15.0)
                    .with_opaque_sky_cover(3.0),
            ),
            weather_tick_override: true,
        }
    }

    /// The serde schema of `T` and every type it nests, derived from the
    /// types (not from a sample value), as canonical JSON: each container's
    /// field names in order, every primitive's exact type (`F64`, `U64`,
    /// `U128`, ...), tuple arity and element order, enum variant names and
    /// payloads, and `Option` inner types.
    fn type_schema<T: serde::Deserialize<'static>>() -> String {
        type_schema_with(|tracer| tracer.trace_simple_type::<T>().map(|(format, _)| format))
    }

    /// [`type_schema`] for a type that nests enums: `trace` traces each
    /// nested enum before the root so every variant is recorded.
    fn type_schema_with(
        trace: impl FnOnce(
            &mut serde_reflection::Tracer,
        ) -> serde_reflection::Result<serde_reflection::Format>,
    ) -> String {
        let mut tracer = serde_reflection::Tracer::new(serde_reflection::TracerConfig::default());
        let root = trace(&mut tracer).expect("trace the type");
        let registry = tracer.registry().expect("every traced type is complete");
        serde_json::to_string(&(root, registry)).expect("serialize the schema")
    }

    fn sha256_hex(text: &str) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The checkpoint schema `PINNED_VERSION` reads, as the SHA-256 of
    /// [`type_schema_with`] over `DwellingCheckpoint`, its nested enums
    /// traced before the root so every variant is recorded.
    const PINNED_VERSION: u32 = 45;
    const PINNED_SCHEMA_SHA256: &str =
        "0647bc02157659cd256f12271c5f19682c6bcefd1837f4203be07413c4108d39";

    /// The checkpoint's serde schema, including the embedded
    /// `ThermalSnapshot` and every type it nests, is the one pinned for the
    /// current `CHECKPOINT_VERSION`. Any field added, removed, renamed,
    /// reordered or retyped changes the schema, and the version gate is only
    /// sound if that change comes with a version bump: bump
    /// `CHECKPOINT_VERSION` and re-pin both constants together.
    #[test]
    fn checkpoint_shape_is_pinned_to_its_version() {
        let schema = type_schema_with(|tracer| {
            tracer
                .trace_simple_type::<crate::health::WarmupOutcome>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<crate::health::WarmupCheck>()
                .map(|_| ())?;
            // The persisted two-variant physics profile.
            tracer.trace_simple_type::<PhysicsProfile>().map(|_| ())?;
            // The actor-facing environment maps' nested enums: the
            // equipment telemetry's and core outputs' power, fuel and
            // operating-mode records.
            tracer
                .trace_simple_type::<hares_types::ElectricPower>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_types::FuelType>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_types::OperatingMode>()
                .map(|_| ())?;
            // The checkpointed electrical service's classification enums.
            tracer
                .trace_simple_type::<hares_types::ServicePhase>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_types::ElectricalStandard>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_types::BusbarRule>()
                .map(|_| ())?;
            // The thermal snapshot's explicit input lifecycle phase and
            // ground-domain face map.
            tracer
                .trace_simple_type::<hares_envelope::ThermalInputPhase>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_physics::kiva_2d::FoundationFace>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<hares_physics::duct_model::MechanicalVentilationDirection>()
                .map(|_| ())?;
            tracer
                .trace_simple_type::<DwellingCheckpoint>()
                .map(|(format, _)| format)
        });
        let fingerprint = sha256_hex(&schema);
        assert_eq!(
            fingerprint, PINNED_SCHEMA_SHA256,
            "the checkpoint schema changed: bump CHECKPOINT_VERSION and re-pin \
             PINNED_VERSION and PINNED_SCHEMA_SHA256 together. Actual fingerprint: \
             {fingerprint}. Schema:\n{schema}"
        );
        assert_eq!(
            CHECKPOINT_VERSION, PINNED_VERSION,
            "CHECKPOINT_VERSION changed: re-pin PINNED_SCHEMA_SHA256 for the new version"
        );
    }

    /// Each kind of change the tripwire must catch, as the field type before
    /// and after the change: the schemas differ for every pair, and a
    /// field's schema is part of its container's, so the pinned fingerprint
    /// fails on each.
    #[test]
    fn type_schema_distinguishes_every_kind_of_retype() {
        mod before {
            #[derive(serde::Deserialize)]
            pub enum Mode {
                Heat,
                Cool,
            }
        }
        mod after {
            #[derive(serde::Deserialize)]
            pub enum Mode {
                Heat,
                Off,
            }
        }

        for (change, before, after) in [
            ("f64 to u64", type_schema::<f64>(), type_schema::<u64>()),
            ("u32 to i64", type_schema::<u32>(), type_schema::<i64>()),
            (
                "tuple arity in a Vec element",
                type_schema::<Vec<(usize, f64, f64)>>(),
                type_schema::<Vec<(usize, f64)>>(),
            ),
            (
                "tuple element order in a Vec element",
                type_schema::<Vec<(usize, f64, f64)>>(),
                type_schema::<Vec<(f64, usize, f64)>>(),
            ),
            (
                "unit enum variant rename",
                type_schema::<before::Mode>(),
                type_schema::<after::Mode>(),
            ),
            (
                "Option inner type",
                type_schema::<Option<f64>>(),
                type_schema::<Option<u64>>(),
            ),
        ] {
            assert_ne!(before, after, "the schema must change on a {change}");
        }
    }

    #[test]
    fn electrical_service_checkpoint_round_trips_and_validates_every_rule() {
        let services = [
            hares_types::ElectricalService::north_america_split_phase(),
            hares_types::ElectricalService {
                main_breaker_a: Some(100),
                busbar_rating_a: Some(125),
                ..hares_types::ElectricalService::north_america_split_phase()
            },
            hares_types::ElectricalService {
                main_breaker_a: Some(63),
                busbar_rating_a: Some(80),
                ..hares_types::ElectricalService::iec_single_phase_230v()
            },
            hares_types::ElectricalService {
                main_breaker_a: Some(100),
                ..hares_types::ElectricalService::iec_three_phase_400v()
            },
        ];
        for service in services {
            let record = ElectricalServiceCheckpoint::from(service);
            assert_eq!(
                record.to_service().expect("valid service converts"),
                service
            );
            assert_eq!(
                hares_types::ElectricalService::try_from(record).expect("TryFrom converts"),
                service
            );
            let mut cp = populated_checkpoint();
            cp.electrical.service = record;
            cp.validate_for_json()
                .expect("a valid service checkpoint validates");
        }

        let valid = ElectricalServiceCheckpoint::from(hares_types::ElectricalService {
            main_breaker_a: Some(100),
            busbar_rating_a: Some(125),
            ..hares_types::ElectricalService::north_america_split_phase()
        });
        for (label, service, expected) in [
            (
                "zero main breaker",
                ElectricalServiceCheckpoint {
                    main_breaker_a: Some(0),
                    ..valid
                },
                "main_breaker_a",
            ),
            (
                "busbar below main breaker",
                ElectricalServiceCheckpoint {
                    main_breaker_a: Some(200),
                    busbar_rating_a: Some(125),
                    ..valid
                },
                "busbar_rating_a",
            ),
            (
                "single phase carrying a line-to-line voltage",
                ElectricalServiceCheckpoint {
                    phase: hares_types::ServicePhase::SinglePhase,
                    line_to_line_v: Some(240.0),
                    ..valid
                },
                "line_to_line_v",
            ),
            (
                "split phase without a line-to-line voltage",
                ElectricalServiceCheckpoint {
                    line_to_line_v: None,
                    ..valid
                },
                "line_to_line_v",
            ),
            (
                "non-finite line-to-neutral voltage",
                ElectricalServiceCheckpoint {
                    line_to_neutral_v: f64::NAN,
                    ..valid
                },
                "line_to_neutral_v",
            ),
        ] {
            let err = service
                .to_service()
                .expect_err("the malformed service must fail closed");
            assert!(
                err.to_string().contains(expected),
                "{label}: expected the error to name '{expected}', got: {err}"
            );
            let mut cp = populated_checkpoint();
            cp.electrical.service = service;
            let err = cp
                .validate_for_json()
                .expect_err("validate_for_json rejects the malformed service");
            assert!(
                err.to_string().contains(expected),
                "{label}: validate_for_json must name '{expected}', got: {err}"
            );
        }
    }

    #[test]
    fn validate_for_json_rejects_invalid_occupancy_multiplier() {
        for bad in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut cp = populated_checkpoint();
            cp.occupancy_multiplier = bad;
            let err = cp
                .validate_for_json()
                .expect_err("an invalid occupancy multiplier must be rejected");
            assert!(
                err.to_string().contains("occupancy_multiplier"),
                "the error names the field for {bad}: {err}"
            );
        }
    }

    #[test]
    fn validate_for_json_rejects_invalid_last_external_weather() {
        let valid = || hares_input::WeatherTick::new(1_700_000_000, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0);
        let mut cp = populated_checkpoint();
        cp.last_external_weather = Some(valid());
        cp.validate_for_json()
            .expect("a physically valid recorded tick validates");

        for (label, tick) in [
            (
                "non-finite dry bulb",
                hares_input::WeatherTick::new(1_700_000_000, f64::NAN, 0.5, 0.0, 0.0, 0.0, 2.0),
            ),
            ("dew point above dry bulb", valid().with_dew_point_c(25.0)),
            (
                "out-of-range wind speed",
                hares_input::WeatherTick::new(1_700_000_000, 10.0, 0.5, 0.0, 0.0, 0.0, 61.0),
            ),
        ] {
            cp.last_external_weather = Some(tick);
            let err = cp
                .validate_for_json()
                .expect_err("an invalid recorded tick must be rejected");
            assert!(
                err.to_string().contains("last_external_weather"),
                "{label}: the error names the field: {err}"
            );
        }
    }

    #[test]
    fn deserialize_gated_rejects_invalid_last_external_weather() {
        let mut cp = populated_checkpoint();
        cp.last_external_weather = Some(hares_input::WeatherTick::new(
            1_700_000_000,
            10.0,
            0.5,
            0.0,
            0.0,
            0.0,
            61.0,
        ));
        let json = serde_json::to_vec(&cp).expect("serialize the malformed checkpoint");

        let err = DwellingCheckpoint::deserialize_gated(&json)
            .expect_err("the JSON decoder rejects an invalid recorded tick");
        assert!(
            err.to_string().contains("last_external_weather"),
            "the error names the invalid field: {err}"
        );
    }

    #[test]
    fn validate_for_json_rejects_non_finite_ground_domain_state() {
        let finite_ground = || {
            vec![hares_envelope::GroundDomainSnapshot {
                domain_index: 0,
                faces: vec![
                    hares_physics::kiva_2d::FoundationFace::Floor,
                    hares_physics::kiva_2d::FoundationFace::Wall,
                ],
                state: hares_physics::kiva_2d::GroundDomainState {
                    cell_temperatures_c: vec![12.5, 13.0, -0.0],
                    pending_interface_temperatures_c: vec![18.0, 17.5],
                },
            }]
        };

        let mut cp = populated_checkpoint();
        cp.thermal.ground_domains = finite_ground();
        cp.validate_for_json()
            .expect("finite ground domain state validates for JSON");

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad_cells = populated_checkpoint();
            bad_cells.thermal.ground_domains = finite_ground();
            bad_cells.thermal.ground_domains[0]
                .state
                .cell_temperatures_c[1] = bad;
            let err = bad_cells
                .validate_for_json()
                .expect_err("non-finite ground cell temperature must be rejected");
            assert!(
                err.to_string().contains("ground_domains"),
                "error should identify ground_domains for cell {bad}: {err}"
            );

            let mut bad_pending = populated_checkpoint();
            bad_pending.thermal.ground_domains = finite_ground();
            bad_pending.thermal.ground_domains[0]
                .state
                .pending_interface_temperatures_c[0] = bad;
            let err = bad_pending
                .validate_for_json()
                .expect_err("non-finite ground pending interface temperature must be rejected");
            assert!(
                err.to_string().contains("ground_domains"),
                "error should identify ground_domains for pending {bad}: {err}"
            );
        }
    }

    #[test]
    fn save_then_load_round_trip() {
        let cp = populated_checkpoint();

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();
        let loaded = DwellingCheckpoint::load(&path).unwrap();
        assert_eq!(loaded, cp);
        // The identity fields must survive the round-trip — they are what
        // restore validates against, so a serialization that dropped them
        // would silently regress restore to positional matching.
        assert_eq!(loaded.equipment_states[0].name, "EV");
        assert_eq!(loaded.equipment_states[0].equipment_id, 3);
        assert_eq!(loaded.equipment_states[0].blob, vec![1, 2, 3]);
        assert_eq!(
            loaded.occupancy_multiplier, 0.75,
            "the runtime occupancy multiplier survives the round trip"
        );
        assert_eq!(
            loaded.thermal.natural_ventilation_open_fraction_override,
            Some(0.4),
            "the runtime open-fraction override survives the round trip"
        );
        assert_eq!(
            loaded
                .last_external_weather
                .expect("the tick survives")
                .dew_point_c,
            Some(-1.25),
            "the authoritative dew point survives the checkpoint round trip verbatim"
        );
    }

    #[test]
    fn multi_zone_humidity_round_trip() {
        let cp = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 42,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 100,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![(ZoneId(1), 0.008), (ZoneId(2), 0.012), (ZoneId(3), 0.006)],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();
        let loaded = DwellingCheckpoint::load(&path).unwrap();
        assert_eq!(loaded.humidity_states.len(), 3);
        assert_eq!(loaded.humidity_states[0], (ZoneId(1), 0.008));
        assert_eq!(loaded.humidity_states[1], (ZoneId(2), 0.012));
        assert_eq!(loaded.humidity_states[2], (ZoneId(3), 0.006));
    }

    #[test]
    fn version_mismatch_rejected() {
        let cp = DwellingCheckpoint {
            format_version: 1, // intentionally wrong — older than CHECKPOINT_VERSION
            bldg_id: 1,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 0,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![(ZoneId(1), 0.005)],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();

        let err = DwellingCheckpoint::load(&path).unwrap_err();
        assert!(
            err.to_string().contains("version mismatch"),
            "expected version mismatch error, got: {err}"
        );
    }

    /// A checkpoint written by the build one version behind is rejected by
    /// the version gate in `deserialize_gated`, naming both versions: the
    /// previous schema's sections cannot parse into this build's.
    #[test]
    fn previous_version_checkpoint_is_rejected() {
        let mut body: serde_json::Value =
            serde_json::to_value(populated_checkpoint()).expect("serialize the checkpoint");
        body["format_version"] = serde_json::json!(CHECKPOINT_VERSION - 1);
        let json_bytes = serde_json::to_vec(&body).expect("serialize the v-1 blob");

        let err = DwellingCheckpoint::deserialize_gated(&json_bytes).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint version mismatch")
                && msg.contains(&format!("file={}", CHECKPOINT_VERSION - 1))
                && msg.contains(&format!("expected={CHECKPOINT_VERSION}")),
            "a one-version-behind checkpoint must be rejected by the gate with both \
             versions named; got: {msg}"
        );
    }

    #[test]
    fn old_version_checkpoint_rejected_as_version_mismatch_not_parse_error() {
        // A checkpoint written by a pre-v7 build carries tuple-shaped
        // `actor_states` this build's schema cannot parse. The format-version
        // gate must reject such a file with a version mismatch naming both
        // versions — the actionable error — before any schema-dependent
        // deserialisation, not as a parse failure naming a field the reader
        // cannot act on.
        let body = serde_json::json!({
            "format_version": 6,
            "bldg_id": 1,
            "timestep_index": 0,
            "equipment_states": [],
            "rng_state": vec![0u8; 32],
            "envelope_state": [],
            "humidity_states": [[1, 0.005]],
            "fluid_states": [],
            "rng_stream": 0,
            "rng_word_pos": 0,
            "thermal_last_u": [],
            "lwr_t_prev_c": [],
            "interior_surface_temps": [],
            "interior_surface_prev_temps": [],
            // Pre-v7 shape: (name, blob) tuples, no schema_version.
            "actor_states": [["OldActor", [1, 2, 3]]],
            "prior_electrical_summary": {
                "pv_generation_w": 0.0,
                "base_load_w": 0.0,
                "net_grid_w": 0.0,
                "battery_power_w": 0.0,
                "ev_power_w": 0.0,
                "actual_pv_w": 0.0,
            },
        });
        let json_bytes = serde_json::to_vec(&body).expect("serialize test fixture");
        let file_bytes = crate::checksum::write_with_sha256(&json_bytes);

        let (_dir, path) = checkpoint_path();
        std::fs::write(&path, &file_bytes).expect("write test fixture");

        let err = DwellingCheckpoint::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint version mismatch")
                && msg.contains("file=6")
                && msg.contains(&format!("expected={CHECKPOINT_VERSION}")),
            "a pre-v7 checkpoint must be rejected by the version gate with both versions named; got: {msg}"
        );
        assert!(
            !msg.contains("parse failed"),
            "the rejection must come from the version gate, not schema parsing; got: {msg}"
        );
    }

    /// A checkpoint from the schema immediately before
    /// `consecutive_step_failures` joined `EquipmentStateCheckpoint`
    /// (format_version 12, equipment states without the field) must be
    /// rejected by the version gate with both versions named. The body is
    /// otherwise exactly this build's schema, so a full parse that ran
    /// before the gate would report a missing field instead of the
    /// actionable version mismatch.
    #[test]
    fn v12_checkpoint_without_step_failures_rejected_by_the_version_gate() {
        let mut body: serde_json::Value =
            serde_json::to_value(populated_checkpoint()).expect("serialize the checkpoint");
        body["format_version"] = serde_json::json!(12);
        let mut removed = 0;
        for state in body["equipment_states"]
            .as_array_mut()
            .expect("equipment_states is an array")
            .iter_mut()
        {
            if state
                .as_object_mut()
                .expect("each equipment state is an object")
                .remove("consecutive_step_failures")
                .is_some()
            {
                removed += 1;
            }
        }
        assert!(
            removed > 0,
            "the fixture must carry the field for its removal to be the schema change under test"
        );
        let json_bytes = serde_json::to_vec(&body).expect("serialize the v12 blob");
        let file_bytes = crate::checksum::write_with_sha256(&json_bytes);

        let (_dir, path) = checkpoint_path();
        std::fs::write(&path, &file_bytes).expect("write the v12 blob");

        let err = DwellingCheckpoint::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint version mismatch")
                && msg.contains("file=12")
                && msg.contains(&format!("expected={CHECKPOINT_VERSION}")),
            "a v12 checkpoint must be rejected by the version gate with both versions named; got: {msg}"
        );
        assert!(
            !msg.contains("parse failed"),
            "the rejection must come from the version gate, not schema parsing; got: {msg}"
        );
    }

    #[test]
    fn deserialize_gated_rejects_malformed_bytes_loudly() {
        // The Python byte-level restore paths call `deserialize_gated`
        // directly on raw caller-supplied bytes, with no SHA-256 pre-check.
        // Bytes that are not JSON at all must produce a typed
        // `checkpoint parse failed` error, not a panic and not a silently
        // substituted default.
        let err = DwellingCheckpoint::deserialize_gated(b"this is not json").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint parse failed"),
            "malformed bytes must fail loudly; got: {msg}"
        );

        // Valid JSON carrying the current format_version but a structurally
        // invalid body must likewise fail at the full parse — not be
        // misreported as a version mismatch (the versions agree).
        let body = serde_json::json!({
            "format_version": CHECKPOINT_VERSION,
            "bldg_id": "not-a-number",
        });
        let err = DwellingCheckpoint::deserialize_gated(
            &serde_json::to_vec(&body).expect("serialize test fixture"),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint parse failed"),
            "a matching-version but invalid body must fail at the full parse; got: {msg}"
        );
        assert!(
            !msg.contains("version mismatch"),
            "the versions agree, so the failure must not be reported as a mismatch; got: {msg}"
        );
    }

    #[test]
    fn deserialize_gated_reports_missing_or_mistyped_format_version_as_parse_failure() {
        for body in [
            serde_json::json!({ "bldg_id": 1 }),
            serde_json::json!({ "format_version": CHECKPOINT_VERSION.to_string(), "bldg_id": 1 }),
        ] {
            let json_bytes = serde_json::to_vec(&body).expect("serialize test fixture");
            let err = DwellingCheckpoint::deserialize_gated(&json_bytes).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("checkpoint parse failed"),
                "an absent or mistyped format_version must fail the parse loudly; got: {msg}"
            );
            assert!(
                !msg.contains("version mismatch"),
                "no version was readable, so the error must not be a mismatch; got: {msg}"
            );
        }
    }

    #[test]
    fn checkpoint_profile_is_top_level_required_and_strictly_parsed() {
        let mut cp = populated_checkpoint();
        cp.physics_profile = PhysicsProfile::Fast;
        let value = serde_json::to_value(&cp).expect("serialize the checkpoint");
        assert_eq!(
            value["physics_profile"],
            serde_json::json!("fast"),
            "physics_profile must serialize as a top-level checkpoint field"
        );
        let bytes = serde_json::to_vec(&value).expect("serialize the checkpoint");
        let decoded =
            DwellingCheckpoint::deserialize_gated(&bytes).expect("the checkpoint decodes");
        assert_eq!(
            decoded.physics_profile,
            PhysicsProfile::Fast,
            "the persisted profile round-trips"
        );

        let mut missing = value.clone();
        missing
            .as_object_mut()
            .expect("the checkpoint is an object")
            .remove("physics_profile");
        let err = DwellingCheckpoint::deserialize_gated(
            &serde_json::to_vec(&missing).expect("serialize the profile-less checkpoint"),
        )
        .expect_err("a checkpoint without physics_profile must not deserialize");
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint parse failed") && msg.contains("physics_profile"),
            "an absent physics_profile must fail the full parse naming the field; got: {msg}"
        );

        let mut unknown = value;
        unknown["physics_profile"] = serde_json::json!("turbo");
        let err = DwellingCheckpoint::deserialize_gated(
            &serde_json::to_vec(&unknown).expect("serialize the unknown-profile checkpoint"),
        )
        .expect_err("an unknown physics_profile token must not deserialize");
        let msg = err.to_string();
        assert!(
            msg.contains("checkpoint parse failed") && msg.contains("turbo"),
            "an unknown physics_profile must fail the full parse naming the token; got: {msg}"
        );
    }

    #[test]
    fn sha256_corruption_rejected() {
        let cp = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 1,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 0,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![(ZoneId(1), 0.005)],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();

        // Corrupt one byte in the JSON body (after the `sha256:` prefix line)
        let mut file_bytes = std::fs::read(&path).unwrap();
        let nl_pos = file_bytes.iter().position(|&b| b == b'\n').unwrap();
        // Flip a bit in the JSON payload
        if nl_pos + 10 < file_bytes.len() {
            file_bytes[nl_pos + 5] ^= 0x01;
        }
        std::fs::write(&path, &file_bytes).unwrap();

        let err = DwellingCheckpoint::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("SHA-256") || msg.contains("checksum"),
            "expected SHA-256 checksum error, got: {msg}"
        );
    }

    #[test]
    fn prior_electrical_summary_round_trip() {
        let summary = ElectricalSummary {
            pv_generation_w: 5000.0,
            base_load_w: 2500.0,
            net_grid_w: 1000.0,
            battery_power_w: 1500.0,
            ev_power_w: 3000.0,
            actual_pv_w: 4500.0,
        };
        let cp = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 7,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 12,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![(ZoneId(1), 0.005)],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: summary.clone(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();
        let loaded = DwellingCheckpoint::load(&path).unwrap();
        assert_eq!(loaded.prior_electrical_summary, summary);
    }

    /// A checkpoint file returns every float bit for bit: 14.829037328432975
    /// is a value serde_json parses one unit in the last place off unless
    /// its exact round-trip parsing is enabled for every crate.
    #[test]
    fn checkpoint_file_round_trips_floats_exactly() {
        let state = 14.829_037_328_432_975_f64;
        let mut cp = populated_checkpoint();
        cp.thermal.x = vec![state];

        let (_dir, path) = checkpoint_path();
        cp.save(&path).unwrap();
        let loaded = DwellingCheckpoint::load(&path).unwrap();
        assert_eq!(loaded.thermal.x[0].to_bits(), state.to_bits());
    }

    /// Populated finite `env_equipment_telemetry` round-trips through both
    /// `save`/`load` and `to_json_bytes`/`deserialize_gated`, preserving every
    /// owner and finite channel value bit for bit.
    #[test]
    fn populated_finite_telemetry_round_trips_through_save_and_json_bytes() {
        let mut cp = populated_checkpoint();
        let mut hvac = hares_types::Telemetry::new();
        let exact_cop = 14.829_037_328_432_975_f64;
        hvac.insert("power_kw", 3.25);
        hvac.insert("cop", exact_cop);
        let mut humidity = hares_types::Telemetry::new();
        humidity.insert("humidity_semi_implicit_alpha_zone_1", 0.25);
        cp.env_equipment_telemetry.insert("HeatPump".into(), hvac);
        cp.env_equipment_telemetry.insert(
            hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY.into(),
            humidity,
        );

        let bytes = cp.to_json_bytes().expect("serialize finite telemetry");
        let from_bytes =
            DwellingCheckpoint::deserialize_gated(&bytes).expect("deserialize finite telemetry");
        assert_eq!(from_bytes, cp);
        assert_eq!(
            from_bytes.env_equipment_telemetry["HeatPump"]
                .get("cop")
                .map(f64::to_bits),
            Some(exact_cop.to_bits())
        );

        let (_dir, path) = checkpoint_path();
        cp.save(&path).expect("save finite telemetry checkpoint");
        let loaded = DwellingCheckpoint::load(&path).expect("load finite telemetry checkpoint");
        assert_eq!(loaded, cp);
    }

    /// The postcard payload round-trips every field losslessly, including
    /// signed zero: `postcard` encodes `f64` as its IEEE bits, so `-0.0`
    /// comes back with its sign bit intact.
    #[test]
    fn postcard_payload_round_trips_populated_checkpoint_bitwise() {
        let mut cp = populated_checkpoint();
        cp.thermal.x = vec![-0.0, 0.0, 1.5];
        let bytes = cp.to_postcard_payload().expect("encode the payload");
        let decoded =
            DwellingCheckpoint::from_postcard_payload(&bytes).expect("decode the payload");
        assert_eq!(decoded, cp);
        assert_eq!(
            decoded.thermal.x[0].to_bits(),
            (-0.0_f64).to_bits(),
            "signed zero keeps its sign bit through the postcard payload"
        );
        assert_eq!(decoded.thermal.x[1].to_bits(), 0.0_f64.to_bits());
    }

    /// Converged and unconverged warm-up health both survive the positional
    /// binary codec: an empty failing-zone list still has a binary presence,
    /// while JSON omits it for compatibility.
    #[test]
    fn postcard_payload_round_trips_converged_and_unconverged_warmup_health() {
        for failing_zones in [
            vec![],
            vec![crate::health::WarmupZoneResiduals {
                zone: ZoneId(1),
                max_temperature_c: 0.1,
                min_temperature_c: 0.2,
                heating_load: 0.3,
                cooling_load: 0.4,
                failed_checks: vec![crate::health::WarmupCheck::CoolingLoad],
            }],
        ] {
            let converged = failing_zones.is_empty();
            let mut cp = populated_checkpoint();
            cp.health.warmup = crate::health::WarmupOutcome::Ran {
                days_run: 2,
                converged,
                residuals: Some(crate::health::WarmupResiduals {
                    worst_zone: ZoneId(1),
                    max_temperature_c: 0.1,
                    min_temperature_c: 0.2,
                    heating_load: 0.3,
                    cooling_load: 0.4,
                    failing_zones,
                }),
            };

            let bytes = cp.to_postcard_payload().expect("encode warm-up health");
            let decoded =
                DwellingCheckpoint::from_postcard_payload(&bytes).expect("decode warm-up health");

            assert_eq!(decoded, cp);
        }
    }

    /// The ground state's compact JSON representation must not leak into the
    /// binary checkpoint wire: postcard keeps the original plain `Vec<f64>`
    /// field encoding and decodes payloads written by that representation.
    #[test]
    fn ground_domain_postcard_wire_remains_plain_f64_vectors() {
        #[derive(serde::Serialize)]
        struct PlainGroundDomainState {
            cell_temperatures_c: Vec<f64>,
            pending_interface_temperatures_c: Vec<f64>,
        }

        let state = hares_physics::kiva_2d::GroundDomainState {
            cell_temperatures_c: vec![-0.0, 20.5, f64::MIN_POSITIVE, f64::MAX],
            pending_interface_temperatures_c: vec![18.75, -0.0],
        };
        let plain = PlainGroundDomainState {
            cell_temperatures_c: state.cell_temperatures_c.clone(),
            pending_interface_temperatures_c: state.pending_interface_temperatures_c.clone(),
        };
        let plain_bytes = postcard::to_allocvec(&plain).expect("encode the plain binary wire");
        let state_bytes = postcard::to_allocvec(&state).expect("encode the ground state");
        assert_eq!(
            state_bytes, plain_bytes,
            "the ground state's postcard bytes must remain the plain vector encoding"
        );

        let decoded: hares_physics::kiva_2d::GroundDomainState =
            postcard::from_bytes(&plain_bytes).expect("decode the plain binary wire");
        assert_eq!(
            decoded
                .cell_temperatures_c
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            state
                .cell_temperatures_c
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            decoded
                .pending_interface_temperatures_c
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            state
                .pending_interface_temperatures_c
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        );
    }

    fn set_non_finite_failing_zone_residual(cp: &mut DwellingCheckpoint, field: usize) {
        let mut zone = crate::health::WarmupZoneResiduals {
            zone: ZoneId(1),
            max_temperature_c: 0.1,
            min_temperature_c: 0.2,
            heating_load: 0.3,
            cooling_load: 0.4,
            failed_checks: vec![crate::health::WarmupCheck::MaxTemperature],
        };
        match field {
            0 => zone.max_temperature_c = f64::NAN,
            1 => zone.min_temperature_c = f64::NAN,
            2 => zone.heating_load = f64::NAN,
            3 => zone.cooling_load = f64::NAN,
            _ => unreachable!("the case table names four residual fields"),
        }
        cp.health.warmup = crate::health::WarmupOutcome::Ran {
            days_run: 2,
            converged: false,
            residuals: Some(crate::health::WarmupResiduals {
                worst_zone: ZoneId(1),
                max_temperature_c: 0.1,
                min_temperature_c: 0.2,
                heating_load: 0.3,
                cooling_load: 0.4,
                failing_zones: vec![zone],
            }),
        };
    }

    /// Non-finite sections are refused on encode and on decode: the binary
    /// codec runs the same finite-value validation the JSON path does, so a
    /// NaN the JSON path would reject cannot slip through as a valid
    /// postcard payload.
    #[test]
    fn postcard_payload_rejects_non_finite_sections_on_encode_and_decode() {
        type Mutator = fn(&mut DwellingCheckpoint);
        let cases: [(Mutator, &str); 11] = [
            (
                |cp| cp.electrical.net_active_w = f64::NAN,
                "electrical.net_active_w",
            ),
            (
                |cp| cp.prior_electrical_summary.net_grid_w = f64::NAN,
                "prior_electrical_summary.net_grid_w",
            ),
            (
                |cp| {
                    cp.metrics
                        .as_mut()
                        .expect("the populated checkpoint carries metrics")
                        .accumulators
                        .total_electric_energy_j = f64::NAN;
                },
                "total_electric_energy_j",
            ),
            (
                |cp| {
                    cp.metrics
                        .as_mut()
                        .expect("the populated checkpoint carries metrics")
                        .accumulators
                        .comfort_step_count = f64::NAN;
                },
                "comfort_step_count",
            ),
            (
                |cp| {
                    cp.metrics
                        .as_mut()
                        .expect("the populated checkpoint carries metrics")
                        .accumulators
                        .unmet_step_count = f64::INFINITY;
                },
                "unmet_step_count",
            ),
            (
                |cp| cp.health.discarded_state_energy_wh = f64::NAN,
                "health.discarded_state_energy_wh",
            ),
            (
                |cp| set_non_finite_failing_zone_residual(cp, 0),
                "health.warmup.residuals.failing_zones[0].max_temperature_c",
            ),
            (
                |cp| set_non_finite_failing_zone_residual(cp, 1),
                "health.warmup.residuals.failing_zones[0].min_temperature_c",
            ),
            (
                |cp| set_non_finite_failing_zone_residual(cp, 2),
                "health.warmup.residuals.failing_zones[0].heating_load",
            ),
            (
                |cp| set_non_finite_failing_zone_residual(cp, 3),
                "health.warmup.residuals.failing_zones[0].cooling_load",
            ),
            (
                |cp| cp.billing_summaries[0].net_bill_usd = f64::NAN,
                "billing_summaries[0].net_bill_usd",
            ),
        ];
        for (mutate, field) in cases {
            let mut cp = populated_checkpoint();
            mutate(&mut cp);
            let err = cp
                .to_postcard_payload()
                .expect_err("encode refuses the non-finite section");
            assert!(err.to_string().contains(field), "{err}");

            // Build outside the validating encoder to reach the same
            // boundary the fuzzer and fleet wire format use.
            let bytes = postcard::to_allocvec(&cp).expect("encode without validation");
            let err = DwellingCheckpoint::from_postcard_payload(&bytes)
                .expect_err("decode refuses the non-finite section");
            assert!(err.to_string().contains(field), "{err}");
        }
    }

    /// A payload with trailing bytes or a foreign format version is a typed
    /// refusal, not a partial or mis-versioned read.
    #[test]
    fn postcard_payload_rejects_trailing_bytes_and_version_mismatch() {
        let cp = populated_checkpoint();
        let mut bytes = cp.to_postcard_payload().expect("encode the payload");
        bytes.push(0);
        let err = DwellingCheckpoint::from_postcard_payload(&bytes)
            .expect_err("trailing bytes refuse the payload");
        assert!(err.to_string().contains("trailing bytes"), "{err}");

        let mut stale = populated_checkpoint();
        stale.format_version = CHECKPOINT_VERSION - 1;
        let bytes = postcard::to_allocvec(&stale).expect("encode the stale payload");
        let err = DwellingCheckpoint::from_postcard_payload(&bytes)
            .expect_err("a foreign version refuses the payload");
        assert!(err.to_string().contains("version mismatch"), "{err}");
    }

    /// A runtime sidecar state with every field non-default, for the codec
    /// and validation tests.
    fn sample_runtime_state() -> FleetDwellingRuntimeState {
        FleetDwellingRuntimeState {
            grid_voltage_override_pu: Some(0.95),
            grid_frequency_override_hz: Some(59.5),
            price_signal: PriceSignal {
                electricity_price: Some(0.2),
                export_price: Some(0.05),
                ghg_intensity: Some(0.4),
            },
            price_signal_applied: true,
            published_grid: GridState {
                voltage_pu: 0.97,
                frequency_hz: 60.1,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: Some(1.0),
                main_energized_fraction: 0.75,
                sub_buses: vec![SubBusGridState {
                    bus_id: BusId(1),
                    island_bus_voltage_pu: Some(1.0),
                    energized_fraction: 0.5,
                    isolated_from_main: true,
                }],
            },
            published_price_signal: PriceSignal {
                electricity_price: Some(0.18),
                export_price: Some(0.03),
                ghg_intensity: Some(0.31),
            },
            published_electrical: ElectricalSummary {
                pv_generation_w: 1200.0,
                base_load_w: 350.0,
                net_grid_w: -850.0,
                battery_power_w: -500.0,
                ev_power_w: 0.0,
                actual_pv_w: 1180.0,
            },
            pending_dispatch: vec![hares_control::DispatchRequest {
                target: hares_control::DispatchTarget::ByName(std::sync::Arc::from("Battery #1")),
                signal: hares_types::ControlSignal::PowerSetpoint {
                    active_power_w: 2.5,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                priority: hares_control::PriorityTier::Grid,
            }],
            prev_zone_temps: vec![(ZoneId(1), 21.5)],
            prior_zone_temps: vec![(ZoneId(1), 21.0)],
            prev_price_signal: PriceSignal {
                electricity_price: Some(0.19),
                ..Default::default()
            },
            prev_equipment_modes: vec![(
                hares_types::EquipmentId(3),
                Some(hares_types::OperatingMode::On),
            )],
            warned_discarded_state: true,
            island_unserved_warned: true,
            warned_empty_backed_buses: vec![hares_types::BusId(1)],
            observation_warn_once: ObservationWarnOnce {
                dot: true,
                bare: true,
            },
            replay_blockers: vec![hares_types::ReplayBlocker::ExternalInput],
        }
    }

    /// The runtime sidecar state round-trips through postcard and its
    /// external-input fields pass the shared setter bounds.
    #[test]
    fn runtime_state_round_trips_through_postcard() {
        let state = sample_runtime_state();
        state.validate().expect("the sample state is valid");
        let bytes = postcard::to_allocvec(&state).expect("encode the runtime state");
        let decoded: FleetDwellingRuntimeState =
            postcard::from_bytes(&bytes).expect("decode the runtime state");
        assert_eq!(decoded, state);
    }

    /// A runtime state whose published grid is at its defaults (a fully
    /// energized single bus) round-trips through postcard: postcard is not
    /// self-describing, so a `GridState` field skipped at its default value
    /// desynchronizes the decoder and corrupts every following field. The
    /// sample above exercises only non-default grid values.
    #[test]
    fn runtime_state_with_a_default_published_grid_round_trips_through_postcard() {
        let mut state = sample_runtime_state();
        state.published_grid = hares_types::GridState::default();
        state.validate().expect("the default grid is valid");
        let bytes = postcard::to_allocvec(&state).expect("encode the runtime state");
        let decoded: FleetDwellingRuntimeState =
            postcard::from_bytes(&bytes).expect("decode the runtime state");
        assert_eq!(decoded, state);
    }

    /// The runtime validator refuses an out-of-band grid override, a
    /// non-finite price, or a malformed published view, and admits the
    /// exact boundary values.
    #[test]
    fn runtime_state_rejects_out_of_band_inputs_and_malformed_published_views() {
        type Mutator = fn(&mut FleetDwellingRuntimeState);
        let mutators: [(&str, Mutator); 6] = [
            ("grid voltage", |state| {
                state.grid_voltage_override_pu = Some(3.0)
            }),
            ("grid frequency", |state| {
                state.grid_frequency_override_hz = Some(0.0)
            }),
            ("price signal", |state| {
                state.price_signal.electricity_price = Some(f64::INFINITY)
            }),
            ("published price signal", |state| {
                state.published_price_signal.export_price = Some(f64::NAN)
            }),
            ("published grid", |state| {
                state.published_grid.main_energized_fraction = 1.5
            }),
            ("published electrical summary", |state| {
                state.published_electrical.net_grid_w = f64::NEG_INFINITY
            }),
        ];
        for (field, mutate) in mutators {
            let mut state = sample_runtime_state();
            mutate(&mut state);
            let err = state
                .validate()
                .expect_err("the invalid runtime state is refused");
            assert!(
                err.to_string().contains(field),
                "the refusal names {field}: {err}"
            );
        }

        let mut boundary = sample_runtime_state();
        boundary.grid_voltage_override_pu = Some(0.0);
        boundary.grid_frequency_override_hz = Some(80.0);
        boundary.published_grid.main_energized_fraction = 0.0;
        boundary.published_grid.sub_buses[0].energized_fraction = 1.0;
        boundary.validate().expect("the boundary values are valid");
    }

    /// Interest history is keyed state, not an ordered list of independent
    /// events: duplicate ids and non-finite observations cannot restore
    /// unambiguously into the actor shift registers.
    #[test]
    fn runtime_state_rejects_ambiguous_or_non_finite_interest_history() {
        type Mutator = fn(&mut FleetDwellingRuntimeState);
        let cases: [(&str, Mutator); 4] = [
            ("prev_zone_temps", |state| {
                state.prev_zone_temps = vec![(ZoneId(1), 20.0), (ZoneId(1), 21.0)];
            }),
            ("prior_zone_temps", |state| {
                state.prior_zone_temps[0].1 = f64::NAN;
            }),
            ("prev_equipment_modes", |state| {
                let entry = state.prev_equipment_modes[0];
                state.prev_equipment_modes.push(entry);
            }),
            ("previous price signal", |state| {
                state.prev_price_signal.electricity_price = Some(f64::NAN);
            }),
        ];
        for (field, mutate) in cases {
            let mut state = sample_runtime_state();
            mutate(&mut state);
            let err = state
                .validate()
                .expect_err("the invalid interest history is refused");
            assert!(
                err.to_string().contains(field),
                "the refusal names {field}: {err}"
            );
        }
    }

    fn minimal_toml_dwelling(tag: &str, ach: f64) -> crate::Dwelling {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(format!("{tag}.toml"));
        let content = format!(
            r#"building_id = 4242

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = {ach}

[schedule]
occupancy = 0.0
"#
        );
        std::fs::write(&path, content).expect("write minimal TOML");
        crate::Dwelling::from_toml_config(&path).expect("load minimal TOML")
    }

    /// Minimal equipment whose step withdraws a registered telemetry channel,
    /// leaving a NaN marker in `latest_env.equipment_telemetry` on a clean step.
    struct WithdrawingTelemetryEquipment {
        descriptor: hares_types::EquipmentDescriptor,
        telemetry: hares_types::Telemetry,
        core_output: hares_types::CoreOutput,
    }

    impl WithdrawingTelemetryEquipment {
        fn new(name: &str) -> Self {
            let mut telemetry = hares_types::Telemetry::with_capacity(2);
            telemetry.insert("kept_kw", 1.5);
            telemetry.insert("withdrawn_channel", 2.5);
            Self {
                descriptor: hares_types::EquipmentDescriptor {
                    id: hares_types::EquipmentId(0x7101),
                    name: name.to_string(),
                    end_use: hares_types::EndUse::OTHER,
                    equipment_type: std::borrow::Cow::Borrowed("WithdrawingTelemetryEquipment"),
                    zone: None,
                    fuel: hares_types::FuelType::Electric,
                    stage: hares_types::ExecutionStage::Independent,
                    control_capabilities: hares_types::ControlCapabilities::empty(),
                    core_capabilities: hares_types::CoreCapabilities::empty(),
                    telemetry_fields: vec![
                        hares_types::TelemetryField::power_kw("kept_kw", "kept power"),
                        hares_types::TelemetryField::power_kw(
                            "withdrawn_channel",
                            "channel withdrawn on step",
                        ),
                    ],
                    zone_type: None,
                },
                telemetry,
                core_output: hares_types::CoreOutput::default(),
            }
        }
    }

    impl hares_equipment::Equipment for WithdrawingTelemetryEquipment {
        fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: hares_types::EquipmentId,
        ) -> hares_equipment::Result<()> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[hares_types::PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &hares_equipment::EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(
            &mut self,
            _env: &hares_types::EnvironmentState,
        ) -> hares_types::OperatingMode {
            hares_types::OperatingMode::On
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: std::time::Duration,
            _ports: &mut hares_types::PortSlots,
        ) -> Result<(), hares_types::HaresError> {
            self.telemetry.set("kept_kw", 1.5);
            self.telemetry.remove("withdrawn_channel");
            Ok(())
        }

        fn telemetry(&self) -> &hares_types::Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &hares_types::CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &hares_types::ControlSignal,
        ) -> Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    /// Withdrawn (`remove`) and latched (`non_finite_latch`) telemetry entries
    /// fail closed across `save`, `to_json_bytes`, and `Dwelling::save_checkpoint`,
    /// naming the owner and key and leaving no output file behind.
    #[test]
    fn json_checkpoint_rejects_withdrawn_and_latched_telemetry_fail_closed() {
        // Case 1: withdrawn channel (`remove` writes a NaN marker).
        let mut withdrawn_cp = populated_checkpoint();
        let mut withdrawn_tel = hares_types::Telemetry::new();
        withdrawn_tel.insert("kept", 1.5);
        withdrawn_tel.insert("withdrawn_channel", 2.5);
        withdrawn_tel.remove("withdrawn_channel");
        withdrawn_cp
            .env_equipment_telemetry
            .insert("BatteryOne".into(), withdrawn_tel);

        let err = withdrawn_cp
            .to_json_bytes()
            .expect_err("withdrawn channel must fail JSON serialization");
        let msg = err.to_string();
        assert!(
            msg.contains("BatteryOne") && msg.contains("withdrawn_channel"),
            "error must name owner and key, got: {msg}"
        );

        let (dir, path) = checkpoint_path();
        let err = withdrawn_cp
            .save(&path)
            .expect_err("withdrawn channel must fail save");
        let msg = err.to_string();
        assert!(
            msg.contains("BatteryOne") && msg.contains("withdrawn_channel"),
            "save error must name owner and key, got: {msg}"
        );
        assert!(
            !path.exists()
                && std::fs::read_dir(dir.path())
                    .expect("read tempdir")
                    .next()
                    .is_none(),
            "failed save must not leave any checkpoint or temp file behind"
        );

        // Case 2: non-finite latch on an otherwise finite map.
        let mut latched_cp = populated_checkpoint();
        let mut latched_tel = hares_types::Telemetry::new();
        latched_tel.insert("kept", 1.5);
        latched_tel.insert("bad_channel", f64::INFINITY);
        latched_cp
            .env_equipment_telemetry
            .insert("SolarInverter".into(), latched_tel);

        let err = latched_cp
            .to_json_bytes()
            .expect_err("latched telemetry must fail JSON serialization");
        let msg = err.to_string();
        assert!(
            msg.contains("SolarInverter") && msg.contains("bad_channel") && msg.contains("inf"),
            "error must name owner, key, and value, got: {msg}"
        );

        let (dir, path) = checkpoint_path();
        let err = latched_cp
            .save(&path)
            .expect_err("latched telemetry must fail save");
        let msg = err.to_string();
        assert!(
            msg.contains("SolarInverter") && msg.contains("bad_channel") && msg.contains("inf"),
            "save error must name owner, key, and value, got: {msg}"
        );
        assert!(
            !path.exists()
                && std::fs::read_dir(dir.path())
                    .expect("read tempdir")
                    .next()
                    .is_none(),
            "failed save must not leave any checkpoint or temp file behind"
        );

        // Case 3: end-to-end `Dwelling::save_checkpoint` fails closed when a
        // stepped equipment withdrew a telemetry channel.
        let mut dwelling = minimal_toml_dwelling("withdrawn_checkpoint", 0.0);
        dwelling
            .add_equipment(Box::new(WithdrawingTelemetryEquipment::new(
                "WithdrawingUnit",
            )))
            .expect("add withdrawing equipment");
        dwelling.step().expect("step with withdrawn channel");
        let err = dwelling
            .save_checkpoint()
            .expect_err("Dwelling::save_checkpoint must reject withdrawn telemetry");
        let msg = err.to_string();
        assert!(
            msg.contains("WithdrawingUnit") && msg.contains("withdrawn_channel"),
            "save_checkpoint error must name owner and key, got: {msg}"
        );
    }

    /// Non-finite floats in `electrical` and `env_equipment_core` fail closed
    /// on `to_json_bytes` and `save`, naming the offending section/field and
    /// leaving no file behind.
    #[test]
    fn json_checkpoint_rejects_non_finite_electrical_and_core_outputs() {
        // Case 1: non-finite electrical summary field.
        let mut bad_electrical = populated_checkpoint();
        bad_electrical.electrical.net_active_w = f64::NAN;
        let err = bad_electrical
            .to_json_bytes()
            .expect_err("non-finite electrical field must fail JSON serialization");
        assert!(
            err.to_string().contains("electrical.net_active_w"),
            "error must name electrical field, got: {err}"
        );
        let (dir, path) = checkpoint_path();
        bad_electrical
            .save(&path)
            .expect_err("non-finite electrical field must fail save");
        assert!(
            !path.exists()
                && std::fs::read_dir(dir.path())
                    .expect("read tempdir")
                    .next()
                    .is_none(),
            "failed save must not leave any checkpoint or temp file behind"
        );

        // Case 2: non-finite env_equipment_core field.
        let mut bad_core = populated_checkpoint();
        let mut core = hares_types::CoreOutput::default();
        core.flows.thermal_output_w = Some(f64::INFINITY);
        bad_core
            .env_equipment_core
            .insert(hares_types::EquipmentId(42), core);
        let err = bad_core
            .to_json_bytes()
            .expect_err("non-finite core output field must fail JSON serialization");
        let msg = err.to_string();
        assert!(
            msg.contains("42") && msg.contains("flows.thermal_output_w"),
            "error must name equipment id and field, got: {msg}"
        );
        let (dir, path) = checkpoint_path();
        bad_core
            .save(&path)
            .expect_err("non-finite core output field must fail save");
        assert!(
            !path.exists()
                && std::fs::read_dir(dir.path())
                    .expect("read tempdir")
                    .next()
                    .is_none(),
            "failed save must not leave any checkpoint or temp file behind"
        );
    }

    /// A non-finite semi-implicit alpha written to `HumiditySolver` telemetry
    /// fails the step with `NanDetected` naming `"HumiditySolver"`, the key,
    /// and the rejected value.
    #[test]
    fn humidity_solver_non_finite_alpha_fails_step_with_nan_detected() {
        let mut dwelling = minimal_toml_dwelling("humidity_non_finite_alpha", 0.5);
        // Zeroing the humidity solver's zone volume under positive infiltration
        // drives `alpha = m_dot_inf * dt / m_eff` to +inf while leaving the
        // thermal solver's own zone volume intact.
        let zone_ids: Vec<ZoneId> = dwelling.latest_env().zones.iter().map(|z| z.id).collect();
        assert!(!zone_ids.is_empty(), "fixture must have at least one zone");
        for zone_id in zone_ids {
            dwelling
                .humidity_solver
                .config
                .zone_volumes_m3
                .insert(zone_id, 0.0);
        }

        let err = dwelling
            .step()
            .expect_err("non-finite HumiditySolver alpha must fail the step");
        assert!(
            matches!(
                &err,
                hares_types::HaresError::NanDetected { value_name, .. }
                    if value_name.contains(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
                        && value_name.contains(hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA)
                        && value_name.contains("inf")
            ),
            "expected NanDetected naming HumiditySolver, alpha key, and value; got: {err:?}"
        );
    }

    /// A checkpoint written, read and written again is byte-identical:
    /// every section's floats read back with the bits they were written
    /// with (float_roundtrip parsing), so a resumed run holds the written
    /// run's state exactly.
    #[test]
    fn restore_round_trips_every_float_bitwise() {
        let cp = populated_checkpoint();

        let (_dir, path) = checkpoint_path();
        cp.save(&path).expect("save the checkpoint");
        let first = std::fs::read(&path).expect("read the checkpoint file");
        let loaded = DwellingCheckpoint::load(&path).expect("load the checkpoint");
        loaded.save(&path).expect("save the loaded checkpoint");
        let second = std::fs::read(&path).expect("read the rewritten file");
        assert_eq!(
            first, second,
            "the checkpoint file is byte-identical through a read and a rewrite"
        );
        assert_eq!(loaded, cp);
    }

    /// A checkpoint file's tariff state returns every float bit for bit:
    /// the blob re-encodes to the same bytes, so a resumed evaluator bills
    /// with exactly the accruals the interrupted run held.
    #[test]
    fn tariff_state_round_trips_through_the_file_bitwise() {
        use chrono::TimeZone;
        let start = chrono_tz::America::New_York
            .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
            .earliest()
            .expect("start");
        let mut tariff = hares_tariff::ElectricTariff::default();
        tariff.fixed_charges.monthly_usd = 10.0;
        let mut evaluator = hares_tariff::TariffEvaluator::new(
            tariff,
            start,
            start + chrono::Duration::hours(48),
            3600,
        )
        .expect("evaluator");
        for i in 0..30u32 {
            let step_end = start + chrono::Duration::hours(i as i64 + 1);
            evaluator
                .step(2.5, 0.0, 3600.0, step_end)
                .expect("the step folds");
        }
        let blob = evaluator
            .snapshot_state()
            .to_blob()
            .expect("encode the snapshot");

        let cp = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 1,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 30,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: Some(blob),
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let (_dir, path) = checkpoint_path();
        cp.save(&path).expect("save the checkpoint");
        let loaded = DwellingCheckpoint::load(&path).expect("load the checkpoint");
        let saved_blob = cp.tariff_state.as_ref().expect("saved blob");
        let loaded_blob = loaded.tariff_state.as_ref().expect("loaded blob");
        assert_eq!(saved_blob, loaded_blob, "the tariff blob is byte-identical");
        let snapshot =
            hares_tariff::TariffSnapshot::from_blob(loaded_blob).expect("decode the loaded blob");
        assert_eq!(
            hares_tariff::TariffSnapshot::from_blob(saved_blob).expect("decode the saved blob"),
            snapshot
        );
        assert_eq!(snapshot.billing.steps_in_period, 30);
    }

    #[test]
    fn save_returns_err_on_non_writable_path() {
        let cp = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 1,
            physics_profile: PhysicsProfile::Accurate,
            timestep_index: 0,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [0; 32],
            thermal: empty_thermal(),
            humidity_states: vec![(ZoneId(1), 0.005)],
            fluid_states: vec![],
            rng_stream: 0,
            rng_word_pos: 0,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: crate::health::RunHealth::default(),
            electrical: ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: service_checkpoint(),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        };

        let path = std::path::PathBuf::from("/nonexistent-dir-xyz/cp.json");
        let result = cp.save(&path);
        assert!(
            result.is_err(),
            "save() should return Err for a non-writable path, but returned Ok"
        );
    }

    #[test]
    fn save_with_codec_writes_checksummed_json_and_binary_files() {
        let cp = populated_checkpoint();

        let (dir, json_path) = checkpoint_path();
        cp.save_with_codec(&json_path, CheckpointCodec::Json)
            .expect("save JSON checkpoint");
        let json_file = std::fs::read(&json_path).expect("read JSON checkpoint");
        assert_eq!(
            json_file,
            crate::checksum::write_with_sha256(&cp.to_json_bytes().expect("JSON bytes")),
            "the JSON file keeps the existing SHA-256 wrapper and payload bytes"
        );
        assert_eq!(
            DwellingCheckpoint::load(&json_path).expect("load JSON checkpoint"),
            cp
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("read dir").count(),
            1,
            "a successful save leaves only its destination"
        );

        let binary_path = dir.path().join("checkpoint.haresdc");
        cp.save_with_codec(&binary_path, CheckpointCodec::Postcard)
            .expect("save binary checkpoint");
        let binary_file = std::fs::read(&binary_path).expect("read binary checkpoint");
        assert_eq!(
            binary_file,
            crate::checksum::write_with_sha256(
                &cp.to_bytes_with_codec(CheckpointCodec::Postcard)
                    .expect("binary bytes")
            ),
            "the binary file wraps the framed bytes in the SHA-256 checksum line"
        );
        assert_eq!(
            DwellingCheckpoint::load(&binary_path).expect("auto-detect binary checkpoint"),
            cp
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("read dir").count(),
            2,
            "both successful saves leave only their destinations"
        );
    }

    #[test]
    fn save_failure_leaves_no_temp_file_and_keeps_the_io_error() {
        let cp = populated_checkpoint();
        let (dir, destination) = checkpoint_path();
        std::fs::create_dir(&destination).expect("destination directory blocks persist");

        let err = cp
            .save_with_codec(&destination, CheckpointCodec::Json)
            .expect_err("persisting over a directory must fail");
        let message = err.to_string();
        assert!(
            message.contains("checkpoint atomic rename failed"),
            "{message}"
        );
        #[cfg(unix)]
        assert!(
            message.contains(&std::io::Error::from_raw_os_error(21).to_string()),
            "the original io error reaches the caller: {message}"
        );
        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            entries,
            vec![
                destination
                    .file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned()
            ],
            "a failed persist leaves no temporary file behind"
        );

        let (empty_dir, _) = checkpoint_path();
        let missing_parent = empty_dir.path().join("missing").join("cp.haresdc");
        let err = cp
            .save_with_codec(&missing_parent, CheckpointCodec::Postcard)
            .expect_err("creating a temp file in an absent directory must fail");
        let message = err.to_string();
        assert!(
            message.contains("checkpoint temp create failed"),
            "{message}"
        );
        #[cfg(unix)]
        assert!(
            message.contains(&std::io::Error::from_raw_os_error(2).to_string()),
            "the original io error reaches the caller: {message}"
        );
        assert_eq!(
            std::fs::read_dir(empty_dir.path())
                .expect("read dir")
                .count(),
            0,
            "a failed temp creation leaves no file behind"
        );
    }

    /// Both serialized-length estimates cover every multi-zone section the
    /// checkpoint can carry, including the doorway mixing records, per-zone
    /// ventilation flows, ideal-capacity failure counts, zone metric inputs
    /// and zone accumulators.
    #[test]
    fn checkpoint_estimates_cover_every_multi_zone_section() {
        let mut checkpoint = populated_checkpoint();
        checkpoint.thermal.last_mixing = vec![
            hares_envelope::MixingSnapshotRecord {
                connection_id: "living-bedroom-arch".into(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                h_mix_w_k: 32.5,
                mass_flow_kg_s: 0.0625,
                volume_flow_m3_s: 0.052083333333333336,
                open_fraction: 1.0,
            },
            hares_envelope::MixingSnapshotRecord {
                connection_id: "bedroom-sunroom-door".into(),
                from_zone: ZoneId(2),
                to_zone: ZoneId(3),
                h_mix_w_k: 12.0,
                mass_flow_kg_s: 0.025,
                volume_flow_m3_s: 0.020833333333333332,
                open_fraction: 0.5,
            },
        ];
        checkpoint.thermal.zone_ventilation_flow_m3_s =
            vec![(ZoneId(1), 0.015625), (ZoneId(2), 0.0625)];
        checkpoint.thermal.ideal_capacity_failure_counts = vec![(ZoneId(1), 2), (ZoneId(2), 1)];
        let metrics = checkpoint
            .metrics
            .as_mut()
            .expect("the populated checkpoint carries metrics");
        let zone_input = |key: &str, display: &str, id: u16| hares_output::ZoneMetricInputs {
            zone_key: key.to_string(),
            display_name: display.to_string(),
            zone_id: ZoneId(id),
            floor_area_m2: 24.0,
            is_conditioned: true,
            served_by_hvac: true,
            multi_head: false,
            deadband_c: 0.0,
            temperature_slot: 4,
            heating: hares_output::AxisSetpointSnapshot {
                scheduled_slot: Some(5),
                runtime_slot: None,
            },
            cooling: hares_output::AxisSetpointSnapshot {
                scheduled_slot: Some(6),
                runtime_slot: None,
            },
            envelope: hares_output::ZoneEnvelopeSlots {
                wall: Some(7),
                ..hares_output::ZoneEnvelopeSlots::default()
            },
            multi_head_hvac_electric: None,
            multi_head_unmet_heating: None,
            multi_head_unmet_cooling: None,
        };
        metrics.plan.zone_inputs = vec![
            zone_input("living", "Living", 1),
            zone_input("bedroom", "Bedroom", 2),
        ];
        metrics.accumulators.zone_accumulators = vec![
            hares_output::ZoneMetricAccumulatorSnapshot {
                zone_key: "living".into(),
                sum_temp_c: 42.5,
                ..hares_output::ZoneMetricAccumulatorSnapshot::default()
            },
            hares_output::ZoneMetricAccumulatorSnapshot {
                zone_key: "bedroom".into(),
                sum_temp_c: 39.0,
                ..hares_output::ZoneMetricAccumulatorSnapshot::default()
            },
        ];
        checkpoint.health.warmup = crate::health::WarmupOutcome::Ran {
            days_run: 2,
            converged: false,
            residuals: Some(crate::health::WarmupResiduals {
                worst_zone: ZoneId(1),
                max_temperature_c: 0.1,
                min_temperature_c: 0.2,
                heating_load: 0.3,
                cooling_load: 0.4,
                failing_zones: (0u16..256)
                    .map(|index| crate::health::WarmupZoneResiduals {
                        zone: ZoneId(index + 1),
                        max_temperature_c: 0.1,
                        min_temperature_c: 0.2,
                        heating_load: 0.3,
                        cooling_load: 0.4,
                        failed_checks: vec![
                            crate::health::WarmupCheck::MaxTemperature,
                            crate::health::WarmupCheck::MinTemperature,
                            crate::health::WarmupCheck::HeatingLoad,
                            crate::health::WarmupCheck::CoolingLoad,
                        ],
                    })
                    .collect(),
            }),
        };

        let json = serde_json::to_vec(&checkpoint).expect("the checkpoint serializes to JSON");
        let postcard = postcard::to_allocvec(&checkpoint)
            .expect("the checkpoint serializes to postcard bytes");
        assert!(
            checkpoint.estimated_json_len() >= json.len(),
            "JSON estimate {} must cover {} serialized bytes",
            checkpoint.estimated_json_len(),
            json.len()
        );
        assert!(
            checkpoint.estimated_postcard_len() >= postcard.len(),
            "postcard estimate {} must cover {} serialized bytes",
            checkpoint.estimated_postcard_len(),
            postcard.len()
        );
    }
}
