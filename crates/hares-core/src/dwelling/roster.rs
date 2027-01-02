//! Equipment and actor roster changes.
//!
//! Every entrance that changes the equipment or actor roster (assembly
//! included, through [`Dwelling::auto_register_actors`]) follows one
//! discipline: validate the candidate, plan every derived cache against the
//! prospective roster with [`Dwelling::plan_roster_caches`] (which reads
//! `self` and may fail), and only on `Ok` mutate the roster and install the
//! plan with [`Dwelling::install_roster_caches`], which applies the plan and
//! decides nothing (its PV reconciliation registers the surfaces the plan
//! preflighted, asserting that preflight). A rejected change therefore
//! leaves the dwelling exactly as it was.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow::datatypes::Schema;
use chrono_tz::Tz;
use hares_control::DispatchTarget;
use hares_equipment::Equipment;
use hares_equipment::EquipmentZoneBindings;
use hares_equipment::StateTransferPolicy;
use hares_input::{EquipmentSpec, Selection};
use hares_output::{
    Catalogue, CatalogueInput, MetricsCalculator, RowPlan, StreamingRecorder, build_catalogue,
    build_schema as build_schema_from_catalogue, build_schema_for_columns,
    build_schema_for_diagnostics, resolve_selection,
};
use hares_tariff::{ElectricTariff, TariffEvaluator};
use hares_types::{
    AmbientLocation, BusId, CoreOutput, CustomAccumulator, EndUse, EquipmentId, ExecutionStage,
    FluidType, HaresError, HumidityAccumulator, LoopId, PortDeclaration, PortSlotExtension,
    PortSlots, ScheduleSource, Telemetry, TelemetrySlotCache, ThermalAccumulator, ThermostatAxes,
    ThermostatAxis, Warning, ZoneId, telemetry_keys as tk,
};

use crate::Actor;
#[cfg(feature = "profiling")]
use crate::health::ActorTimings;
use crate::resolved::ResolvedEquipment;
use crate::scheduler::{ActorSlot, ExecutionPhase};

use hares_output::recording::{
    OutputRowBindings, ZoneColumnCaches, build_output_column_index, build_output_row_bindings,
    build_zone_column_caches_with_meta, enrich_schema_with_telemetry_units,
};

use super::bus_topology::{self, BusTopology};
use super::dispatcher::{describe_target, target_lost};
use super::recording::{RecordingLayer, actor_telemetry_views, build_envelope_columns};
use super::{
    ActorPricing, ActorSeedState, Dwelling, Result, actor_equipment, build_actors_from_seeds,
    compute_equipment_dispatch_targets, validate_equipment_stage, validate_equipment_zones,
};
/// Whether `name` is an allowed `latest_env.equipment_telemetry` key for the
/// live roster: either a live equipment's name or the synthetic
/// `HumiditySolver` telemetry entry.
pub(super) fn is_live_telemetry_name(
    live_names: &HashMap<String, EquipmentId>,
    name: &str,
) -> bool {
    name == tk::HUMIDITY_SOLVER_TELEMETRY_KEY || live_names.contains_key(name)
}

/// Filters `core` and `telemetry` to the live roster (preserving the
/// synthetic `HumiditySolver` telemetry entry) and reserves capacity for the
/// live roster so end-of-step snapshot inserts do not rehash. Shared by the
/// live `latest_env` refresh and a restore's Phase-1 staging, so a staged
/// snapshot map is filtered exactly as a live one.
pub(super) fn retain_live_snapshots(
    core: &mut HashMap<EquipmentId, CoreOutput>,
    telemetry: &mut HashMap<String, Telemetry>,
    live_ids: &[EquipmentId],
    live_names: &HashMap<String, EquipmentId>,
    equipment_len: usize,
) {
    core.retain(|id, _| live_ids.contains(id));
    telemetry.retain(|name, _| is_live_telemetry_name(live_names, name));
    core.reserve(equipment_len);
    telemetry.reserve(equipment_len + 1);
}

/// The slot caches [`Dwelling::check_step_invariants`] reads one live
/// equipment's invariant telemetry through, so a steady-state step resolves
/// each dense slot without hashing its key. One entry per live equipment in
/// equipment-vector order, rebuilt with the roster: a cache minted against a
/// departed equipment's map never answers for its replacement, and the scan
/// never silently truncates as the roster grows.
pub(super) struct EquipmentInvariantCaches {
    /// One cache per `tank_node_<i>_c` key, parallel to the dwelling's fixed
    /// tank-node key list; empty for non-water-heating equipment.
    pub(super) tank_node_temps: Vec<TelemetrySlotCache>,
    /// The four static EV capacity/degradation keys; unused for non-EV
    /// equipment.
    pub(super) ev_capacity: EvCapacityCaches,
}

/// The four static EV keys [`Dwelling::check_step_invariants`] reads through
/// slot caches.
#[derive(Default)]
pub(super) struct EvCapacityCaches {
    pub(super) capacity_kwh: TelemetrySlotCache,
    pub(super) capacity_kwh_rated: TelemetrySlotCache,
    pub(super) capacity_fade_pct: TelemetrySlotCache,
    pub(super) battery_temp_c: TelemetrySlotCache,
}

/// Builds the invariant-read caches for `equipment`, one entry per equipment
/// in equipment-vector order: the order [`Dwelling::check_step_invariants`]
/// scans, so the zip between the two never truncates a live equipment's
/// reads. Tank-node caches are sized to the dwelling's fixed tank-node key
/// list and allocated only for water heating; EV caches are always present
/// but read only for EV equipment.
pub(super) fn build_invariant_read_caches(
    equipment: &[&dyn Equipment],
    tank_node_key_count: usize,
) -> Vec<EquipmentInvariantCaches> {
    equipment
        .iter()
        .map(|eq| {
            let tank_node_temps = if eq.descriptor().end_use == EndUse::WATER_HEATING {
                vec![TelemetrySlotCache::default(); tank_node_key_count]
            } else {
                Vec::new()
            };
            EquipmentInvariantCaches {
                tank_node_temps,
                ev_capacity: EvCapacityCaches::default(),
            }
        })
        .collect()
}

/// The values the per-step path reads that derive from the equipment and
/// actor rosters. Replaced only by [`Dwelling::install_roster_caches`];
/// empty until assembly installs the first plan.
pub(super) struct RosterCaches {
    /// Equipment indices in stage-rank order.
    pub(super) equipment_execution_order: Vec<usize>,
    /// Per equipment (index-aligned with `equipment`), whether the unit is an
    /// indoor space-conditioning HVAC unit serving the conditioned zone. Built
    /// once per roster from the descriptors; read by the step pipeline's
    /// natural-ventilation interlock, which must never close windows for a
    /// water heater or a ventilation-only fan.
    pub(super) is_indoor_hvac: Vec<bool>,
    /// Equipment ids in equipment-vector order: the start-of-step
    /// `equipment_core` presence check and the per-step snapshot's
    /// positional id lookup both read it.
    pub(super) equipment_ids: Vec<EquipmentId>,
    /// Zone temperatures for the step result, reused every step.
    pub(super) zone_temp_scratch: Vec<(ZoneId, f64)>,
    /// The frozen output row plan: the reused row `record_step` fills, its
    /// validity bitset and local timestamp, and each selection's projection.
    /// Empty until assembly installs the first plan; every write on the step
    /// path goes through its precomputed indices.
    pub(super) row_plan: RowPlan,
    /// The union schema the producer bindings resolve against: the columns
    /// every report's selections span, plus the hidden catalogue suffix a
    /// metrics-enabled mid-run roster change appended. A roster change
    /// rebuilds the bindings against this schema while report projections
    /// keep using only the frozen prefix.
    pub(super) union_schema: Schema,
    /// The columns the bindings may expect (the reports' union plus any
    /// hidden metrics suffix appended by a roster change): an expected
    /// column the union schema cannot place is schema drift.
    pub(super) expected_columns: std::collections::HashSet<String>,
    /// Whether the roster already carried an integrated DC-PV hybrid when
    /// the active report schemas froze. A pre-hybrid report keeps its
    /// original single-aggregate fallback after a hybrid joins; a fresh
    /// hybrid report keeps the balanced producer semantics.
    pub(super) hybrid_at_report_freeze: bool,
    /// The recording layer the step's record path writes through: the
    /// producer bindings, the envelope gain columns and the zone column
    /// caches frozen beside them, and the per-report projections and
    /// projected-row scratch the recorder pushes read.
    pub(super) recording: RecordingLayer,
    /// The output variable catalogue of the current roster: every variable
    /// the model can produce, declared once, typed. Readable from build on,
    /// before the first step.
    pub(super) catalogue: Arc<Catalogue>,
    /// The invariant-read slot caches, one per live equipment in
    /// equipment-vector order (see [`EquipmentInvariantCaches`]).
    pub(super) invariant_reads: Vec<EquipmentInvariantCaches>,
    /// Whether the live roster carries an equipment that integrates a
    /// DC-coupled PV array behind its own AC inverter. Derived from the
    /// roster's declarations and rebuilt on every roster change; read by the
    /// step dispatcher to choose the coordinated site pipeline.
    pub(super) has_dc_coupled_pv: bool,
    /// Whether the live roster carries an inline bypass UPS. Read by the
    /// step dispatcher's coordinated-pipeline trigger.
    pub(super) has_bypass_battery: bool,
    /// Whether the live roster carries a source that transfers onto an
    /// island within the outage step. Read by the step dispatcher's
    /// coordinated-pipeline trigger.
    pub(super) has_immediate_transfer: bool,
    /// The roster-frozen electrical bus topology: which buses exist, which
    /// equipment backs each during an outage, the island components, and the
    /// bottom-up storage order. Rebuilt on every roster change; read on the
    /// step path.
    pub(super) bus_topology: BusTopology,
    /// Whether the topology carries any non-main sub-bus. Read by the step
    /// dispatcher's coordinated-pipeline trigger.
    pub(super) has_sub_buses: bool,
    /// The roster-frozen sequential-allocation plan: which `(zone, axis)`
    /// groups share a load, their sequence order, and each member's share.
    /// Rebuilt on every roster change and re-applied to the equipment after a
    /// checkpoint restore; read on the step path.
    pub(super) sequential_hvac: super::sequential_hvac::SequentialHvacPlan,
    /// Monotonic roster-change counter, incremented by
    /// [`Dwelling::install_roster_caches`] on every roster mutation. Action
    /// target caches key on it so a mid-run roster change invalidates any
    /// expanded equipment-group membership.
    pub(super) roster_epoch: u64,
    /// Per equipment (index-aligned with `equipment`), the cached step
    /// metadata: its resolved declared-port scope (or full-table fallback) and
    /// its applicable thermal validation checks. Rebuilt on every roster
    /// install, live duct-sealing port change, test roster swap, and
    /// checkpoint restore whose scope inputs or port layout changed; an
    /// unchanged checkpoint restore keeps the live caches.
    pub(super) equipment_step_caches: Vec<super::step_scope::EquipmentStepCache>,
    /// Per equipment index: for a crankcase-active heater with an explicit
    /// overlapping paired cooler, that cooler's index; `None` otherwise.
    /// Rebuilt on every roster freeze. The step path reads the reverse map
    /// `paired_hp_heater_for_cooler` to forward a cooler's delivered compressor
    /// runtime fraction to its paired heater.
    pub(super) paired_hp_cooler_for_heater: Vec<Option<usize>>,
    /// Reverse of `paired_hp_cooler_for_heater`: per equipment index, the
    /// heater consuming this paired overlapping cooler's compressor runtime
    /// fraction, when the cooler has one. Read on the step path by
    /// `forward_companion_compressor_rtf`.
    pub(super) paired_hp_heater_for_cooler: Vec<Option<usize>>,
    /// The catalogue digest stamped into the frozen report schemas' metadata,
    /// `Some` once fresh recorders froze a schema and preserved across
    /// frozen-schema updates. `None` when no report schema has frozen, so
    /// provenance falls back to the live catalogue digest.
    pub(super) frozen_catalogue_digest: Option<[u8; 32]>,
}

impl Default for RosterCaches {
    fn default() -> Self {
        Self {
            equipment_execution_order: Vec::new(),
            is_indoor_hvac: Vec::new(),
            equipment_ids: Vec::new(),
            zone_temp_scratch: Vec::new(),
            row_plan: RowPlan::default(),
            union_schema: Schema::empty(),
            expected_columns: std::collections::HashSet::new(),
            hybrid_at_report_freeze: false,
            recording: RecordingLayer::default(),
            catalogue: Arc::new(Catalogue::default()),
            invariant_reads: Vec::new(),
            has_dc_coupled_pv: false,
            has_bypass_battery: false,
            has_immediate_transfer: false,
            bus_topology: BusTopology::default(),
            has_sub_buses: false,
            sequential_hvac: super::sequential_hvac::SequentialHvacPlan::default(),
            roster_epoch: 0,
            equipment_step_caches: Vec::new(),
            paired_hp_cooler_for_heater: Vec::new(),
            paired_hp_heater_for_cooler: Vec::new(),
            frozen_catalogue_digest: None,
        }
    }
}

/// The pre-step port tables and fluid loop-type map, rebuilt from the
/// prospective roster's declarations while no step has run.
struct RebuildPortTables {
    ports: PortSlots,
    rollback_ports: PortSlots,
    fluid_loop_types: HashMap<LoopId, FluidType>,
}

/// What a roster plan does to the live port-slot tables and fluid loop-type
/// map, decided from the prospective roster's declarations without mutating
/// live state.
enum RosterPortPlan {
    /// Before the first step the table is pure layout, rebuilt from the
    /// prospective roster's declarations. Fluid loops follow the live
    /// declarations (a departed declarer frees its loop type), while existing
    /// thermal/humidity/custom coverage is retained.
    Rebuild(Box<RebuildPortTables>),
    /// Once stepping has begun the port layout is fixed: only append-only
    /// extension of newly declared `Thermal`, `Humidity`, and non-conflicting
    /// `Fluid` ports is allowed, applied identically to `ports`,
    /// `rollback_ports`, and (under `observe`) `port_snapshot_buf`.
    /// Undeclared sub-buses and `Custom` domains remain fail-closed.
    Extend {
        extension: PortSlotExtension,
        fluid_loop_types: HashMap<LoopId, FluidType>,
    },
}

/// The output-pipeline part of a roster plan.
enum OutputCachesPlan {
    /// No report is configured and no metrics requested: nothing to plan
    /// or install.
    Disabled,
    /// No rows recorded yet: the schema is rebuilt from the prospective
    /// roster, with the row plan, its producer bindings and one recorder
    /// per report created for it.
    FreshSchema(Box<FreshOutputCaches>),
    /// Rows already recorded: every report's schema, columns, and
    /// projection stay frozen with its destination. The producer bindings
    /// rebuild against the union schema, so surviving entities keep their
    /// own columns and entities added after recording began write only
    /// their own appended columns (or miss their per-equipment column and
    /// leave it null, never writing into another entity's column). When
    /// metrics are requested, the hidden producer suffix of the union row
    /// absorbs newly introduced catalogue columns so the metrics input plan
    /// and per-end-use accumulators can evolve without widening any report.
    FrozenUpdate(Box<FrozenOutputCaches>),
}

/// The frozen-update plan's payload: the report prefix stays frozen while
/// the hidden union producer row may append the catalogue fields a mid-run
/// roster mutation introduced, with the producer bindings, the evolved
/// metrics calculator and the extended union schema installed together.
struct FrozenOutputCaches {
    row_plan: RowPlan,
    bindings: OutputRowBindings,
    union_schema: Schema,
    expected_columns: std::collections::HashSet<String>,
    metrics_calculator: Option<MetricsCalculator>,
}

/// The fresh-schema plan's payload: one recorder per report, the row plan
/// and its producer bindings (the envelope gain columns frozen beside
/// them), and the union schema the bindings resolved against with the
/// columns the reports promise. The metrics accumulator, built when the
/// run requested metrics, rides the same freeze.
struct FreshOutputCaches {
    recorders: Vec<StreamingRecorder>,
    frozen_catalogue_digest: Option<[u8; 32]>,
    row_plan: RowPlan,
    bindings: OutputRowBindings,
    hybrid_at_report_freeze: bool,
    envelope_columns: Vec<super::recording::EnvelopeColumn>,
    union_schema: Schema,
    expected_columns: std::collections::HashSet<String>,
    metrics_calculator: Option<MetricsCalculator>,
}

/// Everything [`Dwelling::plan_roster_caches`] derives from a prospective
/// roster, installed verbatim by [`Dwelling::install_roster_caches`].
pub(super) struct RosterPlan {
    /// `Some` only when the fan roster changed; the update is preflighted
    /// against the live solver and applied deferred after the equipment
    /// commit.
    ventilation_roster: Option<hares_envelope::VentilationRosterUpdate>,
    equipment_id_by_name: HashMap<String, EquipmentId>,
    dispatch_targets: Vec<DispatchTarget>,
    ambient_locations: Vec<AmbientLocation>,
    port_plan: RosterPortPlan,
    /// Per equipment (index-aligned with the prospective `equipment` slice),
    /// the step scopes and validation flags resolved against the prospective
    /// port-slot layout.
    equipment_step_caches: Vec<super::step_scope::EquipmentStepCache>,
    equipment_execution_order: Vec<usize>,
    /// Per equipment (index-aligned with the prospective `equipment` slice),
    /// whether the unit is an indoor space-conditioning HVAC unit serving the
    /// conditioned zone.
    is_indoor_hvac: Vec<bool>,
    equipment_ids: Vec<EquipmentId>,
    /// The current core output of each equipment the environment snapshot
    /// has no entry for yet (equipment joining the dwelling).
    joining_core_outputs: Vec<(EquipmentId, CoreOutput)>,
    /// The current telemetry of each equipment the environment snapshot has
    /// no entry for yet, so actors can observe a joining unit on its first step.
    joining_telemetry: Vec<(String, Telemetry)>,
    zones: ZoneColumnCaches,
    output: OutputCachesPlan,
    /// The catalogue built from the prospective roster's declarations.
    catalogue: Arc<Catalogue>,
    /// The invariant-read slot caches for the prospective roster, one per
    /// equipment in the plan's `equipment` order.
    invariant_reads: Vec<EquipmentInvariantCaches>,
    /// Whether the prospective roster carries an integrated DC-coupled PV
    /// array (a hybrid battery).
    has_dc_coupled_pv: bool,
    /// Whether the prospective roster carries an inline bypass UPS.
    has_bypass_battery: bool,
    /// Whether the prospective roster carries a source that transfers onto
    /// an island within the outage step.
    has_immediate_transfer: bool,
    /// The prospective roster's electrical bus topology.
    bus_topology: BusTopology,
    /// The prospective roster's sequential-allocation plan.
    sequential_hvac: super::sequential_hvac::SequentialHvacPlan,
    /// Per heater index, its paired overlapping cooling compressor, when any.
    paired_hp_cooler_for_heater: Vec<Option<usize>>,
    /// Per cooler index, the heater consuming its compressor runtime fraction.
    paired_hp_heater_for_cooler: Vec<Option<usize>>,
    /// The structured warnings an empty backed sub-bus raises this change.
    empty_backed_bus_warnings: Vec<Warning>,
    /// The full set of backed buses those warnings cover, installed on the
    /// dwelling so a later roster change does not repeat them.
    warned_empty_backed_buses: Vec<BusId>,
}

/// The actor roster a roster change commits: which live actors stay (by
/// position), the built-in actors seeded for equipment joining the
/// dwelling, and actors supplied by the caller.
///
/// Built-in actors are placed after the leading run of kept built-in
/// actors, so built-in actors stay ahead of user actors in registration
/// order; caller-supplied actors are appended as user actors.
pub(super) struct ActorRosterChange {
    pub(super) keep: Vec<bool>,
    /// The warning for each live actor the change evicts because it leaves
    /// one of the actor's targets with no equipment to act on.
    orphaned: Vec<String>,
    insert_at: usize,
    built_in: Vec<Box<dyn Actor>>,
    supplied: Vec<Box<dyn Actor>>,
    next_ev_driver_stream: u64,
}

impl ActorRosterChange {
    /// The committed order: the first `insert_at` kept actors, the
    /// built-in actors, the remaining kept actors, the supplied actors.
    /// Generic so the prospective (borrowed) roster the plan reads and the
    /// committed (owned) roster are arranged by the same code.
    fn arrange<T>(
        kept: impl Iterator<Item = T>,
        insert_at: usize,
        built_in: impl IntoIterator<Item = T>,
        supplied: impl IntoIterator<Item = T>,
    ) -> Vec<T> {
        let mut kept = kept;
        let mut arranged: Vec<T> = kept.by_ref().take(insert_at).collect();
        arranged.extend(built_in);
        arranged.extend(kept);
        arranged.extend(supplied);
        arranged
    }

    pub(super) fn prospective<'a>(&'a self, live: &'a [Box<dyn Actor>]) -> Vec<&'a dyn Actor> {
        Self::arrange(
            live.iter()
                .zip(&self.keep)
                .filter_map(|(actor, &keep)| keep.then_some(actor.as_ref())),
            self.insert_at,
            self.built_in.iter().map(AsRef::as_ref),
            self.supplied.iter().map(AsRef::as_ref),
        )
    }
}

/// Whether Preserve overwrites every candidate thermostat axis: the donor
/// serves each axis the candidate serves.
fn hvac_preserve_overwrites_all(
    donor_axes: ThermostatAxes,
    candidate_axes: ThermostatAxes,
) -> bool {
    [ThermostatAxis::Heating, ThermostatAxis::Cooling]
        .into_iter()
        .all(|axis| !candidate_axes.serves(axis) || donor_axes.serves(axis))
}

/// The candidate's setpoint schedule column indices that Preserve overwrites,
/// excluding columns still referenced by an axis Preserve keeps from the
/// candidate.
fn hvac_overwritten_candidate_column_indices(
    equipment: &dyn Equipment,
    donor_axes: Option<ThermostatAxes>,
    candidate_axes: Option<ThermostatAxes>,
) -> Vec<usize> {
    let (Some(donor_axes), Some(candidate_axes)) = (donor_axes, candidate_axes) else {
        return Vec::new();
    };
    let Some(hares_equipment::EquipmentContinuityState::Hvac(state)) =
        equipment.capture_continuity_state()
    else {
        return Vec::new();
    };
    let transferred = |axis: ThermostatAxis| donor_axes.serves(axis) && candidate_axes.serves(axis);
    let column_index = |source: Option<&ScheduleSource>| match source {
        Some(ScheduleSource::ColumnRef { col_idx, .. }) => Some(*col_idx),
        _ => None,
    };
    let heating = column_index(state.heating_setpoint_source.as_ref());
    let cooling = column_index(state.cooling_setpoint_source.as_ref());
    match (
        transferred(ThermostatAxis::Heating),
        transferred(ThermostatAxis::Cooling),
    ) {
        (true, false) => heating
            .filter(|index| cooling != Some(*index))
            .into_iter()
            .collect(),
        (false, true) => cooling
            .filter(|index| heating != Some(*index))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// The error every rejected add or replace returns: the reason, with the
/// warnings the rejected candidate raised during its own `init` (possibly
/// none). The candidate never joined the dwelling, so its warnings belong
/// to the caller's error, not to the run's log.
fn reject_candidate(err: HaresError, candidate: &mut dyn Equipment) -> HaresError {
    let mut drained: Vec<Warning> = Vec::new();
    candidate.drain_warnings(&mut drained);
    HaresError::RejectedEquipment {
        reason: Box::new(err),
        warnings: drained.iter().map(Warning::to_string).collect(),
    }
}

/// Assigns one equipment its dwelling identity against the equipment already
/// in `existing`: the unassigned sentinel takes the next free id from
/// `next_id`, an explicit non-zero id must not collide with an existing one
/// (except `replace_name`'s evictee, whose id leaves with it), and the write
/// is verified against the descriptor. Returns the next never-reused id.
///
/// The counter is monotonic past every id it issued and every explicit id
/// that could advance it, so the skip loop is normally zero iterations.
/// `u32::MAX` is rejected explicitly: accepting and later removing it would
/// let automatic assignment issue the same boundary id again. Exhaustion is a
/// loud typed error, never a silent duplicate.
///
/// The write lands only when the id actually changes: an equipment being
/// re-registered after `remove_equipment` still carries the initialized mark
/// of its first registration, and a no-op write would trip the identity guard
/// and break the remove then re-add flow for guard-tracking types (EV,
/// Battery).
pub(super) fn assign_equipment_identity(
    eq: &mut dyn Equipment,
    existing: &[Box<dyn Equipment>],
    next_id: u32,
    replace_name: Option<&str>,
) -> Result<u32> {
    let name = eq.descriptor().name.clone();
    let requested = eq.descriptor().id;
    let assigned = if requested.0 == 0 {
        let mut candidate = next_id;
        while existing.iter().any(|e| e.descriptor().id.0 == candidate) {
            candidate = candidate.checked_add(1).ok_or_else(|| {
                HaresError::Equipment(format!(
                    "equipment '{name}': no free equipment id: the never-reused \
                     id counter is exhausted at u32::MAX and every remaining id \
                     is already in use; the dwelling cannot accept more equipment"
                ))
            })?;
        }
        if candidate == u32::MAX {
            return Err(HaresError::Equipment(format!(
                "equipment '{name}': no free equipment id remains below u32::MAX; \
                 issuing the boundary id would exhaust the never-reused counter and \
                 allow its later reuse"
            )));
        }
        EquipmentId(candidate)
    } else {
        if requested.0 == u32::MAX {
            return Err(HaresError::Equipment(format!(
                "equipment id {:?}: equipment '{name}' cannot advance the dwelling's \
                 never-reused id counter past u32::MAX; accepting and later removing \
                 this id would let a subsequent automatic assignment reuse it",
                requested
            )));
        }
        // The exemption applies only on the replace path, where it excludes
        // exactly the evictee (names are unique). The add path has no
        // evictee, so `None` exempts nobody.
        let collides_with = existing.iter().find(|e| {
            e.descriptor().id == requested
                && replace_name.is_none_or(|evictee| e.descriptor().name.as_str() != evictee)
        });
        if let Some(existing) = collides_with {
            return Err(HaresError::Equipment(format!(
                "duplicate equipment id {:?}: equipment '{}' cannot join \
                 a dwelling that already has '{}' on that id; ids are \
                 dwelling-assigned; omit the explicit id and the dwelling \
                 will assign one",
                requested,
                name,
                existing.descriptor().name
            )));
        }
        requested
    };
    if eq.descriptor().id != assigned {
        eq.set_equipment_id(assigned).map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{name}': identity assignment rejected: {err}"
            ))
        })?;
    }
    if eq.descriptor().id != assigned {
        return Err(HaresError::Equipment(format!(
            "equipment '{name}': identity write did not take the assigned id \
             {assigned:?} (descriptor still reports {:?}); check its \
             `Equipment::set_equipment_id` implementation",
            eq.descriptor().id
        )));
    }
    // Advance past every entering id. The explicit and automatic arms above
    // reject `u32::MAX`, so this advance always has a representable successor.
    Ok(match assigned.0.checked_add(1) {
        Some(next) => next_id.max(next),
        None => next_id,
    })
}

impl Dwelling {
    pub(super) fn equipment_refs(&self) -> Vec<&dyn Equipment> {
        self.equipment.iter().map(AsRef::as_ref).collect()
    }

    /// Registers an actor. Duplicate names are rejected, mirroring
    /// [`Self::add_equipment`]: two same-named actors would both dispatch
    /// every step (double-driving an EV, double-managing a battery) with no
    /// signal that one of them is unwanted.
    ///
    /// Actors are called in registration order each timestep. They emit
    /// dispatch requests that are routed through the control dispatcher
    /// by [`hares_control::PriorityTier`].
    ///
    /// # Errors
    ///
    /// `HaresError::Control` when an actor with the same name is already
    /// registered, or when the actor's seeded RNG stream is already
    /// assigned (the private `ensure_actor_rng_pairs_free` guard); the
    /// roster plan's error otherwise, which includes the
    /// actor's own when it cannot act on its targets
    /// ([`Actor::validate_equipment`]). On `Err` the actor roster and
    /// schedule are exactly as before the call.
    pub fn add_actor(&mut self, mut actor: Box<dyn Actor>) -> Result<()> {
        self.ensure_actor_names_free(std::slice::from_ref(&actor))?;
        self.ensure_actor_rng_pairs_free(std::slice::from_ref(&actor), &[])?;
        if self.clock.current_step > 0 {
            actor.initialize_mid_run(&self.equipment_refs(), &self.latest_env);
        }
        let mut change = self.actor_change(vec![true; self.actors.len()]);
        change.supplied.push(actor);
        let plan =
            self.plan_roster_caches(&self.equipment_refs(), &change.prospective(&self.actors))?;
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        self.record_replay_blocker(hares_types::ReplayBlocker::CallerActor);
        Ok(())
    }

    /// The dwelling's output variable catalogue: every variable the built
    /// model can produce, declared once, typed, with its source. Readable
    /// from build on, before the first step; rebuilt on every equipment or
    /// actor roster change.
    ///
    /// The catalogue does not depend on the selected reports: an output
    /// verbosity filters the catalogue's variables to the schema's columns,
    /// it never changes what the model can produce.
    #[must_use]
    pub fn catalogue(&self) -> Arc<Catalogue> {
        Arc::clone(&self.roster.catalogue)
    }

    /// The first report's recorded output schema's column names, in order
    /// (the `Time` label first, then one column per selected variable).
    /// `None` when no report is configured.
    #[must_use]
    pub fn output_column_names(&self) -> Option<Vec<String>> {
        self.recorders.first().map(|r| {
            r.schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect()
        })
    }

    /// The run's report requests: what each report records and where it
    /// goes.
    #[must_use]
    pub fn reports(&self) -> &[hares_input::ReportSpec] {
        &self.reports
    }

    /// Creates and adds an actor from the registry using the provided config.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor type is not registered, or as
    /// [`Self::add_actor`].
    pub fn add_actor_by_name(
        &mut self,
        registry: &crate::actor_registry::ActorRegistry,
        config: crate::actor_registry::ActorConfig,
    ) -> Result<()> {
        let actor = registry.create(config)?;
        self.add_actor(actor)
    }
    fn ensure_actor_names_free(&self, actors: &[Box<dyn Actor>]) -> Result<()> {
        for (i, actor) in actors.iter().enumerate() {
            let name = actor.name();
            if self.actors.iter().any(|a| a.name() == name)
                || actors[..i].iter().any(|a| a.name() == name)
            {
                return Err(HaresError::Control(format!(
                    "duplicate actor name '{name}' is not allowed"
                )));
            }
        }
        Ok(())
    }

    /// The EV-driver collision guard's caller half: a supplied actor that
    /// reports a seeded stream must not hold a `(seed, stream)` pair the
    /// dwelling has already assigned — its own stream's, a live actor's, or
    /// one a built-in build in the same change assigns.
    ///
    /// The named case: the registry EV driver's day roll keys on
    /// `driver_key_material(configured seed, dwelling id)` — byte-identical
    /// to `dwelling_seed(master seed, building id)` when the configured seed
    /// is the run's master seed and the dwelling id is the building id — and
    /// rides the reserved EV-driver stream nonce the first built-in driver
    /// takes, so the two pairs collide deterministically and two actors draw
    /// one keystream. The guard rejects the driver (the roster is unchanged).
    /// Under a declared scenario the dwelling key's bytes 16..24 carry the
    /// scenario id the key material never holds, so the same configuration
    /// does not collide there.
    fn ensure_actor_rng_pairs_free(
        &self,
        supplied: &[Box<dyn Actor>],
        built_in: &[Box<dyn Actor>],
    ) -> Result<()> {
        let mut assigned: HashMap<([u8; 32], u64), String> = HashMap::new();
        assigned.insert(
            (self.rng.get_seed(), self.rng.get_stream()),
            "the dwelling's own stream".to_string(),
        );
        for actor in self.actors.iter().chain(built_in.iter()) {
            if let Some(state) = actor.rng_stream_state() {
                assigned.insert((state.seed, state.stream), actor.name().to_string());
            }
        }
        for actor in supplied {
            let Some(state) = actor.rng_stream_state() else {
                continue;
            };
            if let Some(existing) = assigned.get(&(state.seed, state.stream)) {
                return Err(HaresError::Control(format!(
                    "actor '{}' holds the seeded RNG stream (seed 0x{}, stream {}) \
                     already assigned to {existing}: two consumers of one \
                     (seed, stream) pair draw identical series",
                    actor.name(),
                    state
                        .seed
                        .iter()
                        .take(8)
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                    state.stream
                )));
            }
            assigned.insert((state.seed, state.stream), actor.name().to_string());
        }
        Ok(())
    }

    /// Rebuilds the actor execution plan from current actor registrations.
    ///
    /// Auto-registered actors (BMS, EV driver) receive priority 0 within
    /// [`ExecutionPhase::ActorDecide`]; user-added actors receive priority 10.
    /// The solver feedback actor is registered in
    /// [`ExecutionPhase::SolverFeedback`] to run before all others.
    fn rebuild_schedule(&mut self) {
        self.scheduler.clear();
        self.scheduler.register_solver_feedback();
        for (i, actor) in self.actors.iter().enumerate() {
            let priority = if self.auto_registered_actor_names.contains(actor.name()) {
                0
            } else {
                10
            };
            self.scheduler.register_actor(
                ActorSlot(i),
                ExecutionPhase::ActorDecide,
                priority,
                actor.name(),
            );
        }
    }

    /// Checks the RNG-stream uniqueness contract across a planned actor
    /// change (its supplied and built-in actors against the live actors).
    pub(super) fn check_actor_change_rng_pairs(&self, change: &ActorRosterChange) -> Result<()> {
        self.ensure_actor_rng_pairs_free(&change.supplied, &change.built_in)
    }

    /// An actor roster change that keeps the live actors `keep` selects
    /// and adds nothing yet.
    pub(super) fn actor_change(&self, keep: Vec<bool>) -> ActorRosterChange {
        let insert_at = self
            .actors
            .iter()
            .zip(&keep)
            .filter(|(_, keep)| **keep)
            .take_while(|(actor, _)| self.auto_registered_actor_names.contains(actor.name()))
            .count();
        ActorRosterChange {
            keep,
            orphaned: Vec::new(),
            insert_at,
            built_in: Vec::new(),
            supplied: Vec::new(),
            next_ev_driver_stream: self.next_ev_driver_stream,
        }
    }

    /// An actor roster change for the equipment becoming `after`: a live
    /// actor stays when `keep` selects it, unless the change takes away
    /// the equipment of one of its targets ([`Actor::dispatch_targets`]);
    /// such an actor is evicted with a warning.
    pub(super) fn equipment_change_actors(
        &self,
        after: &[&dyn Equipment],
        keep: impl Fn(&dyn Actor) -> bool,
    ) -> ActorRosterChange {
        let before = self.equipment_refs();
        let mut orphaned = Vec::new();
        let keep_mask = self
            .actors
            .iter()
            .map(|actor| {
                let lost = actor
                    .dispatch_targets()
                    .iter()
                    .find(|t| target_lost(t, &before, after));
                match lost {
                    Some(lost) => {
                        orphaned.push(format!(
                            "actor '{}' is evicted: the roster change leaves its target {} \
                             with no equipment that accepts its signals ({:?})",
                            actor.name(),
                            describe_target(&lost.target),
                            lost.required
                        ));
                        false
                    }
                    None => keep(actor.as_ref()),
                }
            })
            .collect();
        let mut change = self.actor_change(keep_mask);
        change.orphaned = orphaned;
        change
    }

    /// Adds to `change` the built-in actors the actor seeds of `equipment`
    /// build, priced by `tariff`. A seed whose actor name the changed roster
    /// already carries builds nothing; a driver rebuilt from a predecessor in
    /// `rebuilt` takes over its state.
    pub(super) fn seed_built_in_actors(
        &self,
        change: &mut ActorRosterChange,
        equipment: &[Box<dyn Equipment>],
        tariff: Option<&TariffEvaluator>,
        rebuilt: &[&dyn Actor],
        replaced_equipment_name: Option<&str>,
        replaced_equipment_seed: Option<hares_equipment::ActorSeed>,
    ) -> Result<()> {
        let interval_secs = self.clock.time_res.num_seconds() as u32;
        assert!(
            interval_secs > 0,
            "time resolution must be positive; got 0 seconds"
        );
        let steps_per_day = 86_400 / interval_secs as usize;
        let price_schedule: Option<Arc<[f64]>> =
            tariff.and_then(|te| te.price_slice(0, te.total_steps()).map(Arc::from));
        let mut seed_state = ActorSeedState {
            rng: &self.rng,
            next_stream: change.next_ev_driver_stream,
            rebuilt,
            mid_run_environment: (self.clock.current_step > 0).then_some(&self.latest_env),
            replaced_equipment_name,
            replaced_equipment_seed,
        };
        let built_in = build_actors_from_seeds(
            equipment,
            &change.prospective(&self.actors),
            ActorPricing {
                has_tariff: tariff.is_some(),
                price_schedule,
                steps_per_day,
            },
            &self.equipment_id_by_name,
            &mut seed_state,
        )?;
        change.next_ev_driver_stream = seed_state.next_stream;
        change.built_in.extend(built_in);
        Ok(())
    }

    pub(super) fn commit_actor_change(&mut self, change: ActorRosterChange) {
        let built_in_names: Vec<String> = change
            .built_in
            .iter()
            .map(|a| a.name().to_string())
            .collect();
        let evicted: Vec<&str> = self
            .actors
            .iter()
            .zip(&change.keep)
            .filter_map(|(actor, &keep)| (!keep).then_some(actor.name()))
            .collect();
        if !evicted.is_empty() {
            tracing::info!(actors = ?evicted, built_in = ?built_in_names, "actors evicted");
        }
        // An actor the change leaves without a target is evicted with a
        // warning naming it and the target it lost; the eviction is counted
        // in the run's health.
        for warning in change.orphaned {
            self.health.evicted_actors += 1;
            self.warnings.push_from("actors", warning);
        }
        let live = std::mem::take(&mut self.actors);
        self.actors = ActorRosterChange::arrange(
            live.into_iter()
                .zip(change.keep)
                .filter_map(|(actor, keep)| keep.then_some(actor)),
            change.insert_at,
            change.built_in,
            change.supplied,
        );
        self.next_ev_driver_stream = change.next_ev_driver_stream;
        let actors = &self.actors;
        self.auto_registered_actor_names
            .retain(|name| actors.iter().any(|a| a.name() == name));
        self.auto_registered_actor_names.extend(built_in_names);
        // The seeded-stream record refreshes with the roster: the
        // auto-registered actors that hold a dwelling-derived stream (an
        // EV driver's own, fresh or taken over from the driver it
        // replaced). reseed re-derives exactly these; a user actor's own
        // seeded generator (a registry-built driver's config seed) is
        // never the dwelling's to reseed.
        self.seeded_stream_actors = self
            .actors
            .iter()
            .filter(|actor| {
                actor.rng_stream_state().is_some()
                    && self.auto_registered_actor_names.contains(actor.name())
            })
            .map(|actor| actor.name().to_string())
            .collect();
        self.rebuild_schedule();
    }

    /// The change that rebuilds every built-in actor from the equipment's
    /// actor seeds, priced by `tariff`, keeping every user actor. A rebuilt
    /// actor takes over the state of the actor it replaces.
    fn plan_built_in_actor_rebuild(
        &self,
        tariff: Option<&TariffEvaluator>,
    ) -> Result<ActorRosterChange> {
        let keep: Vec<bool> = self
            .actors
            .iter()
            .map(|a| !self.auto_registered_actor_names.contains(a.name()))
            .collect();
        let rebuilt: Vec<&dyn Actor> = self
            .actors
            .iter()
            .zip(&keep)
            .filter_map(|(actor, &keep)| (!keep).then_some(actor.as_ref()))
            .collect();
        let mut change = self.actor_change(keep);
        self.seed_built_in_actors(&mut change, &self.equipment, tariff, &rebuilt, None, None)?;
        Ok(change)
    }

    /// Rebuilds the built-in BMS and EV driver actors from the equipment's
    /// actor seeds with the current tariff's prices.
    ///
    /// Built-in actors run ahead of user actors. A seed whose actor name a
    /// user actor already holds builds nothing. A rebuilt actor takes over
    /// the decision state and telemetry of the actor it replaces: an EV
    /// driver its RNG stream and position too, a battery management actor
    /// everything but the price thresholds of its current day, which it
    /// recomputes from the new prices.
    ///
    /// # Errors
    ///
    /// The roster plan's error; on `Err` the actor roster and schedule are
    /// exactly as before the call.
    pub fn auto_register_actors(&mut self) -> Result<()> {
        let change = self.plan_built_in_actor_rebuild(self.tariff_evaluator.as_ref())?;
        let plan =
            self.plan_roster_caches(&self.equipment_refs(), &change.prospective(&self.actors))?;
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        Ok(())
    }

    /// Configures a tariff evaluator from an electric tariff definition and
    /// rebuilds the built-in actors with its prices.
    ///
    /// The evaluator precomputes prices for the entire simulation horizon so
    /// that `run_timestep` can populate `EnvironmentState.price_signal` before
    /// actors run. Billing accumulation happens post-solver each step.
    ///
    /// Attached after step 0, the tariff bills from the period containing
    /// the attach step: the period keeps the billing cycle's boundary
    /// structure and its fixed and demand charges prorate to the span from
    /// the attach step to the period end. Replacing a tariff closes the
    /// outgoing open period with its accruals (the bill exists) and opens
    /// the new one at the switch step.
    ///
    /// # Errors
    ///
    /// The evaluator's or the roster plan's error. On `Err` the dwelling
    /// keeps its previous tariff, actors, billing summaries and warning log.
    pub fn set_tariff(&mut self, tariff: ElectricTariff, tz: Tz) -> Result<()> {
        let attached_tariff = tariff.clone();
        let parse_warnings = tariff.parse_warnings.clone();
        let attach_step = self.clock.current_step;
        let replacing = self.tariff_evaluator.is_some();
        let start = self.clock.start_time.with_timezone(&tz);
        let end = (self.clock.start_time + self.clock.duration).with_timezone(&tz);
        let interval_secs = self.clock.time_res.num_seconds() as u32;
        let mut evaluator = TariffEvaluator::new(tariff, start, end, interval_secs)?;
        // The evaluator prices step by step from the simulation start; a
        // tariff attached mid-run prices (and bills) from the current step.
        for _ in 0..self.clock.current_step {
            evaluator.advance();
        }
        // The attach instant is the current step's start: the first step the
        // evaluator will fold is this one.
        let attach_time = start
            + chrono::Duration::seconds(self.clock.current_step as i64 * interval_secs as i64);
        if self.clock.current_step > 0 {
            evaluator.activate_at(attach_time)?;
        }
        let change = self.plan_built_in_actor_rebuild(Some(&evaluator))?;
        let plan =
            self.plan_roster_caches(&self.equipment_refs(), &change.prospective(&self.actors))?;
        // Replacing a tariff closes the outgoing open period with its
        // accruals: the bill exists. This commits only after both plans
        // succeeded, so a rejected set_tariff leaves the billing summaries
        // as they were.
        let outgoing_close = match self.tariff_evaluator.take() {
            Some(mut outgoing) => outgoing
                .close_open_period(attach_time)
                .map_err(|err| HaresError::Dwelling(format!("tariff replacement close: {err}")))?,
            None => None,
        };
        // Parse warnings report in every run the tariff is attached to: a
        // tariff parsed once and attached to many dwellings never warns
        // silently.
        for message in parse_warnings {
            self.warnings.push_warning(Warning::new("tariff", message));
        }
        if let Some(summary) = outgoing_close {
            self.billing_summaries.push(summary);
        }
        self.tariff_evaluator = Some(evaluator);
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        self.tariff_record = Some(crate::TariffRecord {
            tariff: attached_tariff,
            zone: tz.name().to_string(),
            attach_step,
        });
        // A replacement closes the outgoing period with the outgoing
        // tariff's accruals through the run's own steps: a replay cannot
        // rebuild that close without those steps, so the run's export
        // refuses.
        if replacing {
            self.record_replay_blocker(hares_types::ReplayBlocker::TariffReplaced);
        }
        Ok(())
    }

    /// Adds equipment to the dwelling, with the built-in actor its actor
    /// seed builds (a battery's BMS, an EV's driver).
    ///
    /// Duplicate equipment names are rejected: the caller must provide
    /// unique names, as construction requires.
    ///
    /// Identity contract (mirrors assembly's entrance validation): the
    /// unassigned sentinel id 0 never survives into the equipment vector
    /// (unassigned equipment receives the dwelling's next never-reused id),
    /// and an explicitly-set id that collides with equipment already in the
    /// dwelling is rejected, naming both. The identity write is verified
    /// (the descriptor must report exactly the assigned id) before the
    /// equipment joins the vector, so a broken `set_equipment_id`
    /// implementation fails registration loudly instead of collapsing
    /// every `EquipmentId`-keyed map onto a shared id.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when a host that publishes declared
    /// telemetry columns tries to join after recording has started, because
    /// the frozen schema cannot gain its columns. Otherwise
    /// [`HaresError::RejectedEquipment`], whose reason is the entrance
    /// validation's or the roster plan's error and which carries the
    /// warnings the equipment raised during its own `init`. On `Err` the
    /// dwelling is exactly as before the call.
    pub fn add_equipment(&mut self, eq: Box<dyn Equipment>) -> Result<()> {
        self.add_equipment_with_actors(eq, Vec::new())
    }

    /// Adds equipment together with user actors that drive it, as one
    /// change: either both join or neither does. A supplied actor holding
    /// the name of the equipment's built-in actor replaces it.
    ///
    /// # Errors
    ///
    /// As [`Self::add_equipment`]; the reason is `HaresError::Control` when
    /// the equipment passes its own validation but a supplied actor's name
    /// is already registered, or when a supplied actor's seeded RNG stream
    /// is already assigned (the private `ensure_actor_rng_pairs_free`
    /// guard).
    pub fn add_equipment_with_actors(
        &mut self,
        eq: Box<dyn Equipment>,
        actors: Vec<Box<dyn Actor>>,
    ) -> Result<()> {
        self.add_equipment_with_actors_impl(eq, actors, false)
    }

    /// Adds an uninitialized host equipment: the entrance assigns its final
    /// `EquipmentId`, builds its `EquipmentConfig` from the dwelling's
    /// context, hands it the resolved electrical service, and runs `init`
    /// before the roster plan or any actor planning, so the equipment's own
    /// `init` observes its final identity and service and the dwelling never
    /// exposes `EquipmentId(0)` or a stale identity.
    ///
    /// Rejected once recording has started: a host equipment publishes
    /// declared telemetry columns, and the frozen output schema cannot gain
    /// them, so the change fails closed rather than silently dropping
    /// columns.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when recording has already started;
    /// otherwise the entrance validation's or the roster plan's error as
    /// [`Self::add_equipment`] returns it.
    pub fn add_uninitialized_equipment(&mut self, eq: Box<dyn Equipment>) -> Result<()> {
        self.add_equipment_with_actors_impl(eq, Vec::new(), true)
    }

    /// The shared body of [`Self::add_equipment_with_actors`] and
    /// [`Self::add_uninitialized_equipment`]. With `initialize`, the
    /// candidate's identity is assigned and its `init` runs (with the
    /// resolved electrical service) after the entrance validation and before
    /// the roster plan, so the equipment's own initialization sees its final
    /// identity; without it the caller has already initialized the candidate.
    fn add_equipment_with_actors_impl(
        &mut self,
        mut eq: Box<dyn Equipment>,
        mut actors: Vec<Box<dyn Actor>>,
        initialize: bool,
    ) -> Result<()> {
        if eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split" {
            return Err(super::live_spec::live_multi_head_rejection(
                &eq.descriptor().name,
            ));
        }
        if self.recording_started() && (initialize || eq.publishes_declared_telemetry_columns()) {
            return Err(HaresError::Equipment(format!(
                "equipment '{}' cannot join after recording has started: its declared \
                 telemetry columns are not in the frozen output schema",
                eq.descriptor().name
            )));
        }
        let supplies_actors = !actors.is_empty();
        let attachment = super::live_spec::take_detached_roster_attachment(&mut eq)
            .map_err(|err| reject_candidate(err, eq.as_mut()))?;
        let mut staged_detached = match attachment {
            Some(super::live_spec::DetachedRosterAttachment::SpecBacked(attachment)) => {
                match super::live_spec::stage_detached_schedule(
                    self.environment.schedule(),
                    *attachment,
                ) {
                    Ok(staged) => Some(staged),
                    Err(err) => return Err(reject_candidate(err, eq.as_mut())),
                }
            }
            Some(super::live_spec::DetachedRosterAttachment::Specless(attachment)) => {
                if let Err(err) = attachment.validate(eq.as_ref(), self.environment.schedule(), &[])
                {
                    return Err(reject_candidate(err, eq.as_mut()));
                }
                None
            }
            None => None,
        };
        let candidate_needs_reconciliation = eq.descriptor().end_use == EndUse::WATER_HEATING
            || super::live_spec::is_wet_appliance_name(eq.descriptor().equipment_type.as_ref())
            || super::live_spec::is_wet_appliance_name(&eq.descriptor().name);
        let mut staged_plain_schedule = None;
        if let Some(staged) = staged_detached.as_mut()
            && (super::live_spec::is_water_heater_spec(&staged.spec)
                || super::live_spec::is_wet_appliance_spec(&staged.spec))
        {
            if staged.schedule.is_none() {
                staged.schedule = Some(self.environment.schedule().clone());
            }
            let schedule = staged.schedule.as_mut().expect("schedule just staged");
            if let Err(err) = self.reconcile_restored_roster_schedules(
                Some(&staged.spec),
                eq.as_ref(),
                schedule,
                None,
            ) {
                return Err(reject_candidate(err, eq.as_mut()));
            }
        } else if candidate_needs_reconciliation {
            let mut schedule = self.environment.schedule().clone();
            if let Err(err) =
                self.reconcile_restored_roster_schedules(None, eq.as_ref(), &mut schedule, None)
            {
                return Err(reject_candidate(err, eq.as_mut()));
            }
            staged_plain_schedule = Some(schedule);
        }
        let remaps = staged_detached
            .as_ref()
            .map_or(&[][..], |staged| staged.remaps.as_slice());
        let planned = self
            .validate_candidate_equipment(&mut eq)
            .and_then(|next_equipment_id| {
                if !remaps.is_empty() && !eq.remap_schedule_columns(remaps)? {
                    return Err(HaresError::Equipment(format!(
                        "equipment '{}' cannot relocate schedule column references for its \
                         restored derived schedule data",
                        eq.descriptor().name
                    )));
                }
                if initialize {
                    self.initialize_host_equipment(eq.as_mut(), None)?;
                }
                self.ensure_actor_names_free(&actors)?;
                let mut equipment = self.equipment_refs();
                equipment.push(eq.as_ref());
                if self.clock.current_step > 0 {
                    for actor in &mut actors {
                        actor.initialize_mid_run(&equipment, &self.latest_env);
                    }
                }
                let mut change = self.actor_change(vec![true; self.actors.len()]);
                change.supplied = actors;
                self.seed_built_in_actors(
                    &mut change,
                    std::slice::from_ref(&eq),
                    self.tariff_evaluator.as_ref(),
                    &[],
                    None,
                    None,
                )?;
                self.ensure_actor_rng_pairs_free(&change.supplied, &change.built_in)?;
                let plan =
                    self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
                Ok((next_equipment_id, change, plan))
            });
        let (next_equipment_id, change, plan) =
            planned.map_err(|err| reject_candidate(err, eq.as_mut()))?;
        let (heating_setpoint, cooling_setpoint) = match staged_detached.as_ref() {
            Some(staged) => self
                .resolved_spec_setpoints(&staged.spec, &staged.override_root)
                .map_err(|err| reject_candidate(err, eq.as_mut()))?,
            None => (None, None),
        };
        let restored_stage_table = match staged_detached.as_ref() {
            Some(staged) => self
                .restored_spec_stage_table(&staged.spec, &staged.override_root)
                .map_err(|err| reject_candidate(err, eq.as_mut()))?,
            None => None,
        };
        let restored_setpoints_reconciled = match staged_detached.as_ref() {
            Some(staged) => Some(
                self.restored_spec_setpoints_reconciled(&staged.spec)
                    .map_err(|err| reject_candidate(err, eq.as_mut()))?,
            ),
            None => None,
        };
        let shared_airflow = self
            .plan_roster_shared_airflow(
                |_| false,
                staged_detached
                    .as_ref()
                    .map(|staged| (&staged.spec, &staged.override_root)),
                Some(eq.as_ref()),
            )
            .map_err(|err| reject_candidate(err, eq.as_mut()))?;
        let mut joined_warnings: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut joined_warnings);
        super::live_spec::apply_shared_airflow_updates(
            &mut self.equipment,
            &shared_airflow.survivor_updates,
        );
        if let Some(airflow_m3_s) = shared_airflow.incoming_airflow_m3_s {
            eq.set_shared_design_airflow_m3_s(airflow_m3_s);
        }
        // Post-registration LUT mutation through the Equipment trait
        // setters is rejected from here on.
        eq.mark_initialized();

        self.next_equipment_id = next_equipment_id;
        for warning in joined_warnings {
            self.warnings.push_warning(warning);
        }
        let resolved_entry =
            ResolvedEquipment::from_equipment(eq.as_ref(), heating_setpoint, cooling_setpoint);
        let eq_name = eq.descriptor().name.clone();
        self.equipment.push(eq);
        // A plain trait-object equipment carries no spec; clear any stale
        // entry so roster-wide spec reconciliation never reads a departed
        // unit's spec. A returned spec-backed box carries its restored spec.
        self.live_equipment_specs.remove(&eq_name);
        self.live_equipment_override_roots.remove(&eq_name);
        self.setpoints_reconciled_by_equipment.remove(&eq_name);
        if let Some(reconciled) = restored_setpoints_reconciled {
            self.setpoints_reconciled_by_equipment
                .insert(eq_name.clone(), reconciled);
        }
        if let Some(schedule) = staged_plain_schedule {
            *self.environment.schedule_mut() = schedule;
        }
        if let Some(mut staged) = staged_detached {
            if let Some(schedule) = staged.schedule.take() {
                *self.environment.schedule_mut() = schedule;
            }
            self.live_equipment_override_roots
                .insert(eq_name.clone(), staged.override_root);
            self.live_equipment_specs
                .insert(eq_name.clone(), staged.spec);
        }
        self.resolved.equipment.push(resolved_entry);
        if let Some(table) = restored_stage_table {
            self.hvac_stage_tables.insert(eq_name, table);
        }
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        // The caller's supplied actors register with the equipment: the
        // same caller-actor surface `add_actor` records, beside the
        // equipment change the call is also one.
        if supplies_actors {
            self.record_replay_blocker(hares_types::ReplayBlocker::CallerActor);
        }
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        Ok(())
    }

    /// Whether any output row has been recorded: the frozen-schema point
    /// past which a host equipment's declared columns cannot join.
    fn recording_started(&self) -> bool {
        self.recorders
            .first()
            .map_or(0, StreamingRecorder::total_rows)
            .max(
                self.metrics_calculator
                    .as_ref()
                    .map_or(0, |c| c.rows_fed() as usize),
            )
            > 0
    }

    /// Initialize a host equipment: reject a reserved stream identity, build
    /// its config from the dwelling's context, hand over the resolved
    /// electrical service, and run `init`, the same sequence the assembly
    /// uses.
    fn initialize_host_equipment(
        &self,
        eq: &mut dyn Equipment,
        replace_name: Option<&str>,
    ) -> Result<()> {
        super::ensure_host_rng_stream_free(eq, &self.equipment, replace_name, self.rng.get_seed())?;
        super::initialize_host_equipment(
            eq,
            super::zone_role_map(&self.blueprint.building)?,
            self.bldg_id,
            self.rng.get_seed(),
            self.electrical_service,
            &self.latest_env,
        )
    }

    /// The entrance validation `add_equipment` runs before a candidate may
    /// join the dwelling: duplicate-name rejection, identity assignment,
    /// declared-zone and ambient-location validation, and (once stepping
    /// has begun) live port-slot extension feasibility. Returns the `next_equipment_id` counter
    /// value this assignment plans to advance to; the caller writes it only
    /// once the roster change is committed (see
    /// [`Self::assign_equipment_identity`]).
    fn validate_candidate_equipment(&self, eq: &mut Box<dyn Equipment>) -> Result<u32> {
        let name = eq.descriptor().name.clone();
        if self.equipment.iter().any(|e| e.descriptor().name == name) {
            return Err(HaresError::Equipment(format!(
                "duplicate equipment name '{}' is not allowed",
                name
            )));
        }
        let planned_next_equipment_id = self.assign_equipment_identity(eq, None)?;
        self.validate_candidate_ports(eq.as_ref(), None)?;
        Ok(planned_next_equipment_id)
    }

    /// The entrance validation `replace_equipment` runs before the swap:
    /// the duplicate-surviving-name contract (the evictee exempt), identity
    /// assignment, declared-zone and ambient-location validation, and (once
    /// stepping has begun) live port-slot extension feasibility.
    fn validate_replacement_equipment(
        &self,
        eq: &mut Box<dyn Equipment>,
        replaced_name: &str,
        pos: usize,
    ) -> Result<u32> {
        let new_name = eq.descriptor().name.clone();
        // A replacement may keep the replaced equipment's own name
        // (replace-in-kind), but a name held by any surviving equipment
        // would collapse `equipment_id_by_name` and misbind every
        // name-keyed snapshot lookup.
        if self
            .equipment
            .iter()
            .enumerate()
            .any(|(i, e)| i != pos && e.descriptor().name == new_name)
        {
            return Err(HaresError::Equipment(format!(
                "duplicate equipment name '{new_name}' is not allowed: it is held by \
                 a surviving equipment; a replacement may reuse only the replaced \
                 equipment's own name"
            )));
        }
        let planned_next_equipment_id = self.assign_equipment_identity(eq, Some(replaced_name))?;
        self.validate_candidate_ports(eq.as_ref(), Some(replaced_name))?;
        Ok(planned_next_equipment_id)
    }

    /// A declared zone must exist in the environment model (a contribution
    /// to an unknown zone would be silently dropped), the building must be
    /// able to supply the candidate's ambient air, and once stepping has
    /// begun every declared port must already be carried by the live table
    /// or be an appendable `Thermal`, `Humidity`, or non-conflicting `Fluid`
    /// slot.
    pub(super) fn validate_candidate_ports(
        &self,
        eq: &dyn Equipment,
        replaced_name: Option<&str>,
    ) -> Result<()> {
        let env_zone_ids: HashSet<ZoneId> = self.latest_env.zones.iter().map(|z| z.id).collect();
        validate_equipment_zones(eq.ports(), &env_zone_ids)?;
        {
            let descriptor = eq.descriptor();
            let fan_physics = eq.ventilation_roster_physics();
            let is_ventilation_fan = fan_physics.is_some();
            let is_conditioning_equipment = descriptor.end_use.is_hvac() || is_ventilation_fan;
            let multi_zone = self.thermal_solver.is_multi_zone();
            if is_conditioning_equipment {
                let bound_zones: Vec<hares_types::ZoneId> = match eq.zone_bindings() {
                    EquipmentZoneBindings::Many(zones) => zones.to_vec(),
                    EquipmentZoneBindings::Single(zone) => vec![zone],
                    EquipmentZoneBindings::None => descriptor.zone.into_iter().collect(),
                };
                if bound_zones.is_empty() && multi_zone {
                    return Err(HaresError::Equipment(format!(
                        "equipment '{}' has no explicit zone binding in a multi-zone building",
                        descriptor.name
                    )));
                }
                for &bound_zone in &bound_zones {
                    super::blueprint::validate_conditioning_equipment_zone(
                        &self.blueprint.building,
                        &descriptor.name,
                        bound_zone,
                        is_ventilation_fan,
                    )?;
                }
                let zone = descriptor.zone.or_else(|| bound_zones.first().copied());
                if let Some(physics) = fan_physics {
                    let target_zone =
                        zone.unwrap_or_else(|| self.thermal_solver.config().indoor_zone_id);
                    super::ventilation_roster::validate_manifest_zone_exclusivity(
                        &descriptor.name,
                        target_zone,
                        &self.ventilation_baseline.manifest_flows,
                    )?;
                    if let Some(zone) = zone {
                        let mut fans: Vec<super::ventilation_roster::FanRosterEntry> = self
                            .equipment
                            .iter()
                            .filter_map(|existing| {
                                let descriptor = existing.descriptor();
                                if replaced_name == Some(descriptor.name.as_str()) {
                                    return None;
                                }
                                existing.ventilation_roster_physics().and_then(|physics| {
                                    descriptor
                                        .zone
                                        .map(|zone| (descriptor.name.clone(), zone, physics))
                                })
                            })
                            .collect();
                        fans.push((descriptor.name.clone(), zone, physics));
                        super::ventilation_roster::validate_fan_roster(&fans)?;
                    }
                }
            }
        }
        validate_equipment_stage(eq)?;
        if let Some(location) = eq.ambient_location() {
            self.environment.check_ambient_location(location)?;
        }
        if self.clock.current_step > 0 {
            self.ensure_ports_satisfied(eq, &env_zone_ids)?;
        }
        Ok(())
    }

    /// Assign and validate one equipment's identity before it joins the
    /// equipment vector: the shared entrance logic of `add_equipment` and
    /// `replace_equipment`.
    ///
    /// - Unassigned (descriptor id 0, whether never set or explicitly
    ///   zeroed): auto-assign the dwelling's next never-reused id.
    /// - Explicit non-zero id: rejected if it collides with an id already
    ///   in the vector (skipping `replace_name`'s evictee on the replace
    ///   path, whose id leaves with it; the add path passes `None` and
    ///   exempts nobody).
    /// - The write is guard-checked inside the equipment (`set_equipment_id`
    ///   rejects post-registration mutation) and lands **before**
    ///   `mark_initialized`, so the authorized path never trips the guard.
    ///   A write that would not change the id (the explicit path, where the
    ///   descriptor already holds the collision-checked value) is skipped;
    ///   otherwise the guard would refuse the *re*-registration of a removed
    ///   equipment, which still carries the initialized mark from its first
    ///   registration while being in no dwelling at the moment of the write.
    /// - Postcondition: `descriptor().id` must equal the assigned value
    ///   exactly. Equality subsumes non-zero (assigned ids start at 1) and
    ///   uniqueness (the counter never issues an in-use id), and catches a
    ///   body that wrote nothing, the wrong field, or a wrong-but-plausible
    ///   value the counter cannot have advanced past.
    ///
    /// Returns the `next_equipment_id` counter value this assignment would
    /// advance to. Does not write it, so a candidate rejected later in its
    /// entrance never consumes an id; the entrance writes it on commit.
    fn assign_equipment_identity(
        &self,
        eq: &mut Box<dyn Equipment>,
        replace_name: Option<&str>,
    ) -> Result<u32> {
        assign_equipment_identity(
            eq.as_mut(),
            &self.equipment,
            self.next_equipment_id,
            replace_name,
        )
    }

    /// Bring the environment's PV state to what the live roster implies.
    ///
    /// Orientation surfaces: rebuild the PV suffix from the live panels,
    /// including geometry when a reorientation stays in the same quantised
    /// surface-ID bucket, so a removed, replaced, or reoriented panel's old
    /// surface leaves with it, a returning or replacement panel finds its
    /// irradiance surface again, and the solar override contract and per-step
    /// irradiance work follow the live roster. Registration is
    /// the plan's preflighted decision applied (see
    /// [`Self::plan_roster_caches`]), never a new one, so it asserts rather
    /// than fails. Roof shading: replace the coverage map with the one
    /// the live panels' attachments and capacities imply, so a departed
    /// panel stops shading its roof and a resized one stops shading it by
    /// its old area. Envelope surfaces are never touched. Called by
    /// [`Self::install_roster_caches`], the single point every roster
    /// change funnels through, only after the change commits, so a
    /// rejected change leaves the environment's PV state as it was.
    fn reconcile_pv_environment(&mut self) {
        let orientations: Vec<hares_equipment::PvOrientation> = self
            .equipment
            .iter()
            .flat_map(|eq| eq.pv_orientations())
            .collect();
        // Rebuild the PV suffix from the live roster, not just its ID set:
        // two orientations can share a quantised ID, and a replacement may
        // change its geometry without leaving that bucket. Clearing first
        // makes the first live panel's geometry authoritative again instead
        // of retaining the evicted panel's geometry through ID dedup.
        self.environment.retain_pv_surfaces(&[]);
        for orientation in orientations {
            self.environment
                .register_pv_orientation(orientation)
                .expect("roster planning preflighted every live PV orientation");
        }
        let attachments: Vec<(u32, f64)> = self
            .equipment
            .iter()
            .flat_map(|eq| eq.pv_roof_attachments())
            .collect();
        self.environment.reconcile_pv_roof_coverage(&attachments);
    }

    /// Removes all equipment. Every actor with a target the equipment
    /// served is evicted with it (see [`Self::remove_equipment`]).
    ///
    /// # Errors
    ///
    /// The roster plan's error; on `Err` the equipment and actor rosters
    /// are exactly as before the call.
    pub fn clear_equipment(&mut self) -> Result<()> {
        let change = self.equipment_change_actors(&[], |_| true);
        let plan = self.plan_roster_caches(&[], &change.prospective(&self.actors))?;
        let removed_schedule_indices: Vec<usize> = self
            .equipment
            .iter()
            .flat_map(|equipment| equipment.schedule_column_indices())
            .collect();
        self.equipment.clear();
        let removed_specs: Vec<EquipmentSpec> = self
            .live_equipment_specs
            .drain()
            .map(|(_, spec)| spec)
            .collect();
        self.live_equipment_override_roots.clear();
        self.resolved.equipment.clear();
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        if !removed_specs.is_empty() || !removed_schedule_indices.is_empty() {
            let removed: Vec<&EquipmentSpec> = removed_specs.iter().collect();
            super::live_spec::retire_live_spec_derived_columns(
                self.environment.schedule_mut(),
                &removed,
                &removed_schedule_indices,
                &[],
                &[],
            );
        }
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        Ok(())
    }

    /// Removes equipment by name and returns it.
    ///
    /// Every actor the removal leaves with a target no remaining equipment
    /// serves ([`Actor::dispatch_targets`]: a unit it names, or the last
    /// unit of an end use it addresses) is evicted, with a dwelling warning
    /// counted in [`crate::RunHealth::evicted_actors`]: a controller without
    /// its equipment is an orphan whose every signal would be rejected, and
    /// its survival would block re-adding a same-named replacement (see
    /// [`Self::add_actor`]). A removal is never refused for an actor's
    /// sake.
    ///
    /// # Errors
    ///
    /// `HaresError::Dwelling` when no equipment has the name; the roster
    /// plan's error otherwise. On `Err` the equipment and actor rosters are
    /// exactly as before the call.
    pub fn remove_equipment(&mut self, name: &str) -> Result<Box<dyn Equipment>> {
        let pos = self
            .equipment
            .iter()
            .position(|e| e.descriptor().name == name)
            .ok_or_else(|| HaresError::Dwelling(format!("equipment '{}' not found", name)))?;
        let (change, plan) = {
            let mut equipment = self.equipment_refs();
            equipment.remove(pos);
            let change = self.equipment_change_actors(&equipment, |_| true);
            let plan = self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
            (change, plan)
        };
        let specless_attachment = if self.live_equipment_specs.contains_key(name) {
            None
        } else {
            super::live_spec::SpeclessScheduleAttachment::capture(
                self.equipment[pos].as_ref(),
                self.environment.schedule(),
            )?
        };
        let staged_removal = {
            let removed_spec = self.live_equipment_specs.get(name);
            let removed_equipment = self.equipment[pos].as_ref();
            let needs_reconciliation = removed_spec.is_some()
                || removed_equipment.descriptor().end_use == EndUse::WATER_HEATING
                || super::live_spec::is_wet_appliance_name(
                    removed_equipment.descriptor().equipment_type.as_ref(),
                )
                || super::live_spec::is_wet_appliance_name(&removed_equipment.descriptor().name);
            if needs_reconciliation {
                let mut staged = self.environment.schedule().clone();
                let attachment = removed_spec.map(|spec| {
                    let surviving: Vec<&EquipmentSpec> = self
                        .live_equipment_specs
                        .iter()
                        .filter(|(surviving, _)| surviving.as_str() != name)
                        .map(|(_, spec)| spec)
                        .collect();
                    let surviving_equipment: Vec<&dyn Equipment> = self
                        .equipment
                        .iter()
                        .filter(|equipment| equipment.descriptor().name != name)
                        .map(AsRef::as_ref)
                        .collect();
                    super::live_spec::detach_live_spec_derived_columns_for_handoff(
                        &mut staged,
                        spec.clone(),
                        self.live_override_root_for(name),
                        &removed_equipment.schedule_column_indices(),
                        &surviving,
                        &surviving_equipment,
                        true,
                    )
                });
                self.reconcile_removed_roster_schedules(name, removed_equipment, &mut staged)?;
                Some((staged, attachment))
            } else {
                None
            }
        };
        let shared_airflow =
            self.plan_roster_shared_airflow(|candidate| candidate == name, None, None)?;
        let evicted_airflow_m3_s =
            self.evicted_standalone_airflow_m3_s(self.equipment[pos].as_ref())?;
        super::live_spec::apply_shared_airflow_updates(
            &mut self.equipment,
            &shared_airflow.survivor_updates,
        );
        let mut removed = self.equipment.remove(pos);
        if let Some(airflow_m3_s) = evicted_airflow_m3_s {
            removed.set_shared_design_airflow_m3_s(airflow_m3_s);
        }
        self.live_equipment_specs.remove(name);
        self.live_equipment_override_roots.remove(name);
        self.resolved.equipment.remove(pos);
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        let (staged, attachment) = match staged_removal {
            Some((staged, attachment)) => {
                let attachment = attachment
                    .map(|attachment| {
                        super::live_spec::DetachedRosterAttachment::SpecBacked(Box::new(attachment))
                    })
                    .or_else(|| {
                        specless_attachment
                            .map(super::live_spec::DetachedRosterAttachment::Specless)
                    });
                (Some(staged), attachment)
            }
            None => (
                None,
                specless_attachment.map(super::live_spec::DetachedRosterAttachment::Specless),
            ),
        };
        if let Some(staged) = staged {
            *self.environment.schedule_mut() = staged;
        }
        let removed = match attachment {
            Some(attachment) => super::live_spec::attach_roster_schedule(removed, attachment),
            None => removed,
        };
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        Ok(removed)
    }

    /// Removes all equipment whose end use is one of `end_uses`, returning
    /// how many were removed. Actors left without a target are evicted
    /// (see [`Self::remove_equipment`]).
    ///
    /// # Errors
    ///
    /// The roster plan's error when any equipment matched; on `Err` the
    /// equipment and actor rosters are exactly as before the call.
    pub fn remove_equipment_by_end_use(&mut self, end_uses: &[EndUse]) -> Result<usize> {
        let removed: Vec<bool> = self
            .equipment
            .iter()
            .map(|e| end_uses.contains(&e.descriptor().end_use))
            .collect();
        let removed_count = removed.iter().filter(|&&r| r).count();
        if removed_count == 0 {
            return Ok(0);
        }
        let (change, plan) = {
            let equipment: Vec<&dyn Equipment> = self
                .equipment
                .iter()
                .zip(&removed)
                .filter_map(|(e, &r)| (!r).then_some(e.as_ref()))
                .collect();
            let change = self.equipment_change_actors(&equipment, |_| true);
            let plan = self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
            (change, plan)
        };
        let removed_names: Vec<String> = self
            .equipment
            .iter()
            .zip(&removed)
            .filter(|(_, is_removed)| **is_removed)
            .map(|(equipment, _)| equipment.descriptor().name.clone())
            .collect();
        let removed_water_heaters = self
            .equipment
            .iter()
            .zip(&removed)
            .filter(|(eq, is_removed)| {
                **is_removed && eq.descriptor().end_use == EndUse::WATER_HEATING
            })
            .count();
        let removed_wet_appliance = self.equipment.iter().zip(&removed).any(|(eq, is_removed)| {
            if !*is_removed {
                return false;
            }
            let desc = eq.descriptor();
            super::live_spec::is_wet_appliance_name(desc.equipment_type.as_ref())
                || super::live_spec::is_wet_appliance_name(&desc.name)
        });
        let removed_schedule_indices: Vec<usize> = self
            .equipment
            .iter()
            .zip(&removed)
            .filter(|(_, is_removed)| **is_removed)
            .flat_map(|(equipment, _)| equipment.schedule_column_indices())
            .collect();
        let mut removed_specs: Vec<EquipmentSpec> = Vec::new();
        for (equipment, is_removed) in self.equipment.iter().zip(&removed) {
            if *is_removed
                && let Some(spec) = self.live_equipment_specs.get(&equipment.descriptor().name)
            {
                removed_specs.push(spec.clone());
            }
        }
        let staged_removal = if !removed_specs.is_empty()
            || !removed_schedule_indices.is_empty()
            || removed_water_heaters > 0
            || removed_wet_appliance
        {
            let mut staged = self.environment.schedule().clone();
            if !removed_specs.is_empty() || !removed_schedule_indices.is_empty() {
                let removed_refs: Vec<&EquipmentSpec> = removed_specs.iter().collect();
                let surviving: Vec<&EquipmentSpec> = self
                    .live_equipment_specs
                    .iter()
                    .filter(|(surviving, _)| {
                        !removed_names.iter().any(|removed| removed == *surviving)
                    })
                    .map(|(_, spec)| spec)
                    .collect();
                let surviving_equipment: Vec<&dyn Equipment> = self
                    .equipment
                    .iter()
                    .filter(|equipment| !removed_names.contains(&equipment.descriptor().name))
                    .map(AsRef::as_ref)
                    .collect();
                super::live_spec::retire_live_spec_derived_columns(
                    &mut staged,
                    &removed_refs,
                    &removed_schedule_indices,
                    &surviving,
                    &surviving_equipment,
                );
            }
            self.reconcile_removed_end_uses_schedules(
                &removed_names,
                removed_water_heaters,
                removed_wet_appliance,
                &mut staged,
            )?;
            Some(staged)
        } else {
            None
        };
        let shared_airflow = self.plan_roster_shared_airflow(
            |candidate| removed_names.iter().any(|removed| removed == candidate),
            None,
            None,
        )?;
        super::live_spec::apply_shared_airflow_updates(
            &mut self.equipment,
            &shared_airflow.survivor_updates,
        );
        for name in &removed_names {
            self.live_equipment_specs.remove(name);
            self.live_equipment_override_roots.remove(name);
        }
        let previous_entries = std::mem::take(&mut self.resolved.equipment);
        let mut remaining_entries = Vec::with_capacity(previous_entries.len() - removed_count);
        for (entry, is_removed) in previous_entries.into_iter().zip(removed) {
            if !is_removed {
                remaining_entries.push(entry);
            }
        }
        self.resolved.equipment = remaining_entries;
        self.equipment
            .retain(|e| !end_uses.contains(&e.descriptor().end_use));
        let live_names: HashSet<&str> = self
            .equipment
            .iter()
            .map(|e| e.descriptor().name.as_str())
            .collect();
        self.live_equipment_specs
            .retain(|name, _| live_names.contains(name.as_str()));
        self.live_equipment_override_roots
            .retain(|name, _| live_names.contains(name.as_str()));
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        if let Some(staged) = staged_removal {
            *self.environment.schedule_mut() = staged;
        }
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        Ok(removed_count)
    }

    /// Replaces equipment by name with new equipment, returning the old
    /// equipment.
    ///
    /// Identity and registration mirror [`Self::add_equipment`]: the
    /// replacement's unassigned sentinel id 0 never survives (it is
    /// auto-assigned), an explicit id may not collide with any *other*
    /// equipment (the evictee's id leaves with it), the identity write is
    /// verified, and the replacement's name may not collide with any
    /// surviving equipment's (the evictee's own name is exempt:
    /// replace-in-kind).
    ///
    /// Actors follow the name while the replacement accepts their signals:
    /// when the replacement keeps the replaced name, the actors targeting
    /// it stay and re-bind to the replacement unless the replacement lacks
    /// a control capability they require ([`Actor::dispatch_targets`]), in
    /// which case they are evicted with a warning, as on removal. An actor
    /// that stays is checked against the replacement
    /// ([`Actor::validate_equipment`]) and refuses it when it cannot act on
    /// it; removing the unit and adding the replacement instead evicts that
    /// actor. A built-in actor also stays only when the replacement's
    /// actor seed equals the replaced equipment's, since the seed carries
    /// the parameters the actor was built with (an EV's capacity, a
    /// battery's mode); otherwise it is evicted and the replacement's seed
    /// builds a fresh one, as if the equipment had been removed and the
    /// replacement added. When the replacement takes another name, every
    /// actor left without a target is evicted, as on removal. The
    /// replacement's actor seed builds its built-in actor unless an actor
    /// already holds that actor's name.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when a host that publishes declared
    /// telemetry columns tries to replace after recording has started,
    /// because the frozen schema cannot gain its columns. Otherwise
    /// [`HaresError::RejectedEquipment`], whose reason is
    /// `HaresError::Dwelling` when no equipment has the name, and the
    /// entrance validation's or the roster plan's error otherwise. On `Err`
    /// the dwelling is exactly as before the call.
    pub fn replace_equipment(
        &mut self,
        name: &str,
        new_equipment: Box<dyn Equipment>,
    ) -> Result<Box<dyn Equipment>> {
        self.replace_equipment_impl(name, new_equipment, false, StateTransferPolicy::Fresh)
    }

    /// Replaces equipment by name with the given state-transfer policy.
    ///
    /// [`StateTransferPolicy::Fresh`] is exactly [`Self::replace_equipment`].
    /// [`StateTransferPolicy::Preserve`] captures the evicted unit's typed
    /// continuity state and applies it to the initialized replacement during
    /// preparation, before roster, schedule, actor, or identity mutations
    /// commit; an unsupported donor or replacement, or a rejected state,
    /// fails closed and leaves the dwelling exactly as before the call.
    ///
    /// # Errors
    ///
    /// As [`Self::replace_equipment`], plus the continuity rejection under
    /// `Preserve`.
    pub fn replace_equipment_with_options(
        &mut self,
        name: &str,
        new_equipment: Box<dyn Equipment>,
        policy: StateTransferPolicy,
    ) -> Result<Box<dyn Equipment>> {
        self.replace_equipment_impl(name, new_equipment, false, policy)
    }

    /// Replaces the equipment named `name` with an uninitialized host
    /// equipment: the entrance assigns the replacement's final
    /// `EquipmentId`, hands it the resolved electrical service, and runs
    /// `init` before the roster plan or any actor planning, so its own
    /// initialization observes its final identity and service.
    ///
    /// Rejected once recording has started, for the same frozen-schema
    /// reason as [`Self::add_uninitialized_equipment`].
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when recording has already started;
    /// otherwise as [`Self::replace_equipment`].
    pub fn replace_uninitialized_equipment(
        &mut self,
        name: &str,
        new_equipment: Box<dyn Equipment>,
    ) -> Result<Box<dyn Equipment>> {
        self.replace_equipment_impl(name, new_equipment, true, StateTransferPolicy::Fresh)
    }

    /// The state-transfer-policy counterpart of
    /// [`Self::replace_uninitialized_equipment`], used by the host-equipment
    /// entrances (Python `CustomEquipment`) so `Preserve` on an unsupported
    /// host class fails closed like every other unsupported target.
    ///
    /// # Errors
    ///
    /// As [`Self::replace_uninitialized_equipment`] and
    /// [`Self::replace_equipment_with_options`].
    pub fn replace_uninitialized_equipment_with_options(
        &mut self,
        name: &str,
        new_equipment: Box<dyn Equipment>,
        policy: StateTransferPolicy,
    ) -> Result<Box<dyn Equipment>> {
        self.replace_equipment_impl(name, new_equipment, true, policy)
    }

    /// The shared body of [`Self::replace_equipment`] and
    /// [`Self::replace_uninitialized_equipment`]. With `initialize`, the
    /// replacement's identity is assigned and its `init` runs (with the
    /// resolved electrical service) after the entrance validation and before
    /// the roster plan.
    fn replace_equipment_impl(
        &mut self,
        name: &str,
        mut new_equipment: Box<dyn Equipment>,
        initialize: bool,
        policy: StateTransferPolicy,
    ) -> Result<Box<dyn Equipment>> {
        if new_equipment.descriptor().equipment_type.as_ref() == "Multi Head Mini Split" {
            return Err(super::live_spec::live_multi_head_rejection(
                &new_equipment.descriptor().name,
            ));
        }
        if self.equipment.iter().any(|equipment| {
            let descriptor = equipment.descriptor();
            descriptor.name == name && descriptor.equipment_type.as_ref() == "Multi Head Mini Split"
        }) {
            return Err(super::live_spec::live_multi_head_rejection(name));
        }
        if self.recording_started()
            && (initialize || new_equipment.publishes_declared_telemetry_columns())
        {
            return Err(HaresError::Equipment(format!(
                "equipment '{}' cannot replace '{name}' after recording has started: its \
                 declared telemetry columns are not in the frozen output schema",
                new_equipment.descriptor().name
            )));
        }
        let mut post_transfer_candidate_attachment =
            None::<super::live_spec::DetachedRosterAttachment>;
        let mut pre_staged_schedule = None::<hares_input::ScheduleTimeSeries>;
        let mut pre_staged_candidate = None::<super::live_spec::RestoredDetachedSchedule>;
        let planned = self
            .equipment
            .iter()
            .position(|e| e.descriptor().name == name)
            .ok_or_else(|| HaresError::Dwelling(format!("equipment '{name}' not found")))
            .and_then(|pos| {
                let donor_axes = self.equipment[pos].thermostat_axes();
                let candidate_axes = new_equipment.thermostat_axes();
                let hvac_preserve_overwrites_all_candidate_axes = policy
                    == StateTransferPolicy::Preserve
                    && donor_axes
                        .zip(candidate_axes)
                        .is_some_and(|(donor, candidate)| {
                            hvac_preserve_overwrites_all(donor, candidate)
                        });
                let hvac_partial_preserve = policy == StateTransferPolicy::Preserve
                    && donor_axes.is_some()
                    && candidate_axes.is_some()
                    && !hvac_preserve_overwrites_all_candidate_axes;
                let next_equipment_id =
                    self.validate_replacement_equipment(&mut new_equipment, name, pos)?;
                if initialize {
                    self.initialize_host_equipment(new_equipment.as_mut(), Some(name))?;
                }
                // Take the candidate's retained schedule attachment before
                // continuity runs: a partial-overlap HVAC Preserve must
                // restore and remap the candidate's untransferred columns
                // before continuity installs the donor sources.
                let candidate_attachment =
                    super::live_spec::take_detached_roster_attachment(&mut new_equipment)?;
                match candidate_attachment {
                    Some(super::live_spec::DetachedRosterAttachment::SpecBacked(attachment))
                        if hvac_partial_preserve =>
                    {
                        let mut staged = self.environment.schedule().clone();
                        let restored = super::live_spec::restore_detached_schedule_into(
                            &mut staged,
                            *attachment,
                        )?;
                        if !restored.remaps.is_empty() {
                            match new_equipment.remap_schedule_columns(&restored.remaps) {
                                Ok(true) => {}
                                Ok(false) => {
                                    return Err(HaresError::Equipment(format!(
                                        "equipment '{}' cannot relocate schedule column references \
                                         for its restored derived schedule data",
                                        new_equipment.descriptor().name
                                    )));
                                }
                                Err(err) => return Err(err),
                            }
                        }
                        pre_staged_schedule = Some(staged);
                        pre_staged_candidate = Some(restored);
                    }
                    Some(super::live_spec::DetachedRosterAttachment::SpecBacked(attachment)) => {
                        post_transfer_candidate_attachment = Some(
                            super::live_spec::DetachedRosterAttachment::SpecBacked(attachment),
                        );
                    }
                    Some(super::live_spec::DetachedRosterAttachment::Specless(attachment))
                        if !hvac_preserve_overwrites_all_candidate_axes =>
                    {
                        let ignored = if hvac_partial_preserve {
                            hvac_overwritten_candidate_column_indices(
                                new_equipment.as_ref(),
                                donor_axes,
                                candidate_axes,
                            )
                        } else {
                            Vec::new()
                        };
                        attachment.validate(
                            new_equipment.as_ref(),
                            self.environment.schedule(),
                            &ignored,
                        )?;
                    }
                    // Full-overwrite HVAC Preserve replaces every candidate
                    // source, so its obsolete attachment imposes no layout
                    // requirement.
                    Some(super::live_spec::DetachedRosterAttachment::Specless(_)) | None => {}
                }
                super::state_transfer::transfer_continuity_state(
                    self.equipment[pos].as_ref(),
                    new_equipment.as_mut(),
                    policy,
                )?;
                Ok((
                    pos,
                    next_equipment_id,
                    donor_axes,
                    hvac_preserve_overwrites_all_candidate_axes,
                ))
            })
            .and_then(
                |(
                    pos,
                    next_equipment_id,
                    donor_axes,
                    hvac_preserve_overwrites_all_candidate_axes,
                )| {
                    let seed_unchanged =
                        self.equipment[pos].actor_seed() == new_equipment.actor_seed();
                    let mut equipment = self.equipment_refs();
                    equipment[pos] = new_equipment.as_ref();
                    let mut change = self.equipment_change_actors(&equipment, |a| {
                        seed_unchanged
                            || !self.auto_registered_actor_names.contains(a.name())
                            || !a.dispatch_targets().iter().any(
                                |t| matches!(&t.target, DispatchTarget::ByName(n) if **n == *name),
                            )
                    });
                    let rebuilt = super::state_transfer::rebuilt_actor_predecessors(
                        &self.actors,
                        &change.keep,
                        &self.auto_registered_actor_names,
                        policy,
                    );
                    self.seed_built_in_actors(
                        &mut change,
                        std::slice::from_ref(&new_equipment),
                        self.tariff_evaluator.as_ref(),
                        &rebuilt,
                        Some(name),
                        self.equipment[pos].actor_seed(),
                    )?;
                    let plan =
                        self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
                    Ok((
                        pos,
                        next_equipment_id,
                        donor_axes,
                        hvac_preserve_overwrites_all_candidate_axes,
                        change,
                        plan,
                    ))
                },
            );
        let (
            pos,
            next_equipment_id,
            donor_axes,
            hvac_preserve_overwrites_all_candidate_axes,
            change,
            plan,
        ) = planned.map_err(|err| reject_candidate(err, new_equipment.as_mut()))?;
        let specless_evicted_attachment = if self.live_equipment_specs.contains_key(name) {
            None
        } else {
            super::live_spec::SpeclessScheduleAttachment::capture(
                self.equipment[pos].as_ref(),
                self.environment.schedule(),
            )
            .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?
        };
        let mut staged_replace: Option<super::live_spec::StagedRosterReplace> = None;
        let candidate_needs_reconciliation = new_equipment.descriptor().end_use
            == EndUse::WATER_HEATING
            || super::live_spec::is_wet_appliance_name(
                new_equipment.descriptor().equipment_type.as_ref(),
            )
            || super::live_spec::is_wet_appliance_name(&new_equipment.descriptor().name);
        let target_needs_reconciliation = self.equipment[pos].descriptor().end_use
            == EndUse::WATER_HEATING
            || super::live_spec::is_wet_appliance_name(
                self.equipment[pos].descriptor().equipment_type.as_ref(),
            )
            || super::live_spec::is_wet_appliance_name(&self.equipment[pos].descriptor().name);
        if self.live_equipment_specs.contains_key(name)
            || post_transfer_candidate_attachment.is_some()
            || pre_staged_schedule.is_some()
            || candidate_needs_reconciliation
            || target_needs_reconciliation
            || specless_evicted_attachment.is_some()
        {
            let mut staged = pre_staged_schedule
                .take()
                .unwrap_or_else(|| self.environment.schedule().clone());
            let target_spec = self.live_equipment_specs.get(name).cloned();
            let target_attachment = if let Some(evicted_spec) = target_spec.as_ref() {
                let protected: Vec<&EquipmentSpec> = self
                    .live_equipment_specs
                    .iter()
                    .filter(|(surviving, _)| surviving.as_str() != name)
                    .map(|(_, spec)| spec)
                    .collect();
                let mut surviving_equipment: Vec<&dyn Equipment> = self
                    .equipment
                    .iter()
                    .filter(|equipment| equipment.descriptor().name != name)
                    .map(AsRef::as_ref)
                    .collect();
                // A plain trait-object replacement may read the same derived
                // column as its target. Protect the incoming reference too,
                // or detaching the target would zero the replacement's input.
                // After continuity, the candidate's own references are every
                // transferred donor column and any retained candidate column.
                surviving_equipment.push(new_equipment.as_ref());
                Some(super::live_spec::DetachedRosterAttachment::SpecBacked(
                    Box::new(
                        super::live_spec::detach_live_spec_derived_columns_for_handoff(
                            &mut staged,
                            evicted_spec.clone(),
                            self.live_override_root_for(name),
                            &self.equipment[pos].schedule_column_indices(),
                            &protected,
                            &surviving_equipment,
                            false,
                        ),
                    ),
                ))
            } else {
                specless_evicted_attachment
                    .map(super::live_spec::DetachedRosterAttachment::Specless)
            };
            let (candidate_spec, candidate_override_root, candidate_remaps, lease_guard) =
                if let Some(restored) = pre_staged_candidate.take() {
                    (
                        Some(restored.spec),
                        Some(restored.override_root),
                        Vec::new(),
                        restored.lease_guard,
                    )
                } else if let Some(super::live_spec::DetachedRosterAttachment::SpecBacked(
                    attachment,
                )) = post_transfer_candidate_attachment.take()
                {
                    match super::live_spec::restore_detached_schedule_into(&mut staged, *attachment)
                    {
                        Ok(restored) => (
                            Some(restored.spec),
                            Some(restored.override_root),
                            restored.remaps,
                            restored.lease_guard,
                        ),
                        Err(err) => {
                            return Err(reject_candidate(err, new_equipment.as_mut()));
                        }
                    }
                } else {
                    (None, None, Vec::new(), None)
                };
            if !hvac_preserve_overwrites_all_candidate_axes && !candidate_remaps.is_empty() {
                match new_equipment.remap_schedule_columns(&candidate_remaps) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(reject_candidate(
                            HaresError::Equipment(format!(
                                "equipment '{}' cannot relocate schedule column references \
                                 for its restored derived schedule data",
                                new_equipment.descriptor().name
                            )),
                            new_equipment.as_mut(),
                        ));
                    }
                    Err(err) => return Err(reject_candidate(err, new_equipment.as_mut())),
                }
            }
            if let Err(err) = self.reconcile_restored_roster_schedules(
                candidate_spec.as_ref(),
                new_equipment.as_ref(),
                &mut staged,
                Some(name),
            ) {
                return Err(reject_candidate(err, new_equipment.as_mut()));
            }
            staged_replace = Some(super::live_spec::StagedRosterReplace {
                schedule: staged,
                evicted_attachment: target_attachment,
                candidate_spec,
                candidate_override_root,
                _lease_guard: lease_guard,
            });
        }
        let candidate_setpoints = match staged_replace.as_ref().and_then(|staged| {
            staged
                .candidate_spec
                .as_ref()
                .zip(staged.candidate_override_root.as_ref())
        }) {
            Some((spec, override_root)) => Some(
                self.resolved_spec_setpoints(spec, override_root)
                    .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?,
            ),
            None => None,
        };
        let candidate_stage_table = match staged_replace.as_ref().and_then(|staged| {
            staged
                .candidate_spec
                .as_ref()
                .zip(staged.candidate_override_root.as_ref())
        }) {
            Some((spec, override_root)) => self
                .restored_spec_stage_table(spec, override_root)
                .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?,
            None => None,
        };
        let candidate_setpoints_reconciled = match staged_replace
            .as_ref()
            .and_then(|staged| staged.candidate_spec.as_ref())
        {
            Some(spec) => Some(
                self.restored_spec_setpoints_reconciled(spec)
                    .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?,
            ),
            None => None,
        };
        let shared_airflow = self
            .plan_roster_shared_airflow(
                |candidate| candidate == name,
                staged_replace.as_ref().and_then(|staged| {
                    staged
                        .candidate_spec
                        .as_ref()
                        .zip(staged.candidate_override_root.as_ref())
                }),
                Some(new_equipment.as_ref()),
            )
            .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?;
        let evicted_airflow_m3_s = self
            .evicted_standalone_airflow_m3_s(self.equipment[pos].as_ref())
            .map_err(|err| reject_candidate(err, new_equipment.as_mut()))?;
        // The evicted equipment's deferred step warnings drain before it
        // leaves: unstamped before the first step, stamped with the step in
        // flight after. Every call into equipment code happens before the
        // change is committed.
        let mut drained: Vec<Warning> = Vec::new();
        self.equipment[pos].drain_warnings(&mut drained);
        if self.clock.current_step > 0 {
            for warning in &mut drained {
                warning.step_index = Some(self.clock.current_step);
            }
        }
        new_equipment.drain_warnings(&mut drained);
        super::live_spec::apply_shared_airflow_updates(
            &mut self.equipment,
            &shared_airflow.survivor_updates,
        );
        if let Some(airflow_m3_s) = shared_airflow.incoming_airflow_m3_s {
            new_equipment.set_shared_design_airflow_m3_s(airflow_m3_s);
        }
        new_equipment.mark_initialized();

        self.next_equipment_id = next_equipment_id;
        for warning in drained {
            self.warnings.push_warning(warning);
        }
        let new_name = new_equipment.descriptor().name.clone();
        let mut old = std::mem::replace(&mut self.equipment[pos], new_equipment);
        if let Some(airflow_m3_s) = evicted_airflow_m3_s {
            old.set_shared_design_airflow_m3_s(airflow_m3_s);
        }
        let previous_reconciliation = if candidate_setpoints_reconciled.is_none()
            && new_name == name
            && self.equipment[pos].thermostat_axes().is_some()
        {
            self.setpoints_reconciled_by_equipment.get(name).cloned()
        } else {
            None
        };
        let mut restored_candidate_spec = None;
        let mut restored_candidate_override_root = None;
        let old = if let Some(staged_replace) = staged_replace {
            *self.environment.schedule_mut() = staged_replace.schedule;
            restored_candidate_spec = staged_replace.candidate_spec;
            restored_candidate_override_root = staged_replace.candidate_override_root;
            match staged_replace.evicted_attachment {
                Some(attachment) => super::live_spec::attach_roster_schedule(old, attachment),
                None => old,
            }
        } else {
            old
        };
        // A trait-object replacement carries no resolved spec from which to
        // refresh inspection metadata. Never serve the evicted DX unit's
        // stage table under the replacement's reused name.
        self.live_equipment_specs.remove(name);
        self.live_equipment_specs.remove(&new_name);
        self.live_equipment_override_roots.remove(name);
        self.live_equipment_override_roots.remove(&new_name);
        self.setpoints_reconciled_by_equipment.remove(name);
        self.setpoints_reconciled_by_equipment.remove(&new_name);
        if let Some(reconciled) = candidate_setpoints_reconciled {
            self.setpoints_reconciled_by_equipment
                .insert(new_name.clone(), reconciled);
        } else if let Some(previous) = previous_reconciliation {
            self.setpoints_reconciled_by_equipment
                .insert(new_name.clone(), previous);
        }
        if let Some(spec) = restored_candidate_spec {
            if let Some(override_root) = restored_candidate_override_root {
                self.live_equipment_override_roots
                    .insert(new_name.clone(), override_root);
            }
            self.live_equipment_specs.insert(new_name.clone(), spec);
        }
        self.hvac_stage_tables.remove(name);
        self.multi_head_stage_tables.remove(name);
        self.multi_head_stage_tables.remove(&new_name);
        if let Some(table) = candidate_stage_table {
            self.hvac_stage_tables.insert(new_name.clone(), table);
        }
        // The replacement's read-back may describe a different equipment
        // (name, identity, end use, resolved parameters and live DER
        // metadata), so rebuild its whole entry.
        let mut entry = match candidate_setpoints {
            Some((heating_setpoint, cooling_setpoint)) => ResolvedEquipment::from_equipment(
                self.equipment[pos].as_ref(),
                heating_setpoint,
                cooling_setpoint,
            ),
            None => ResolvedEquipment::from_replacement(
                self.equipment[pos].as_ref(),
                self.resolved.equipment.get(pos),
            ),
        };
        // Preserved HVAC continuity carries the donor's live setpoint schedule
        // sources on the axes both donor and replacement serve, so the
        // resolved provenance reports those same sources even when the
        // replacement takes a new name. An axis the donor does not serve
        // keeps the replacement's own resolved provenance.
        if let Some(previous) = self.resolved.equipment.get(pos) {
            super::state_transfer::apply_preserved_hvac_provenance(
                &mut entry,
                previous,
                donor_axes,
                self.equipment[pos].thermostat_axes(),
                policy,
            );
        }
        self.resolved.equipment[pos] = entry;
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        // Name-based filtering cannot distinguish replacement-in-kind from
        // the evicted equipment, and an explicitly reused id is already
        // present in the core map. Refresh both snapshots from the
        // replacement now rather than exposing its predecessor until the
        // next step.
        self.snapshot_equipment_entry(pos);
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        Ok(old)
    }

    /// Monotonic pre-step port-slot rebuild: the layout
    /// [`PortSlots::from_declarations`] derives from the live declarations,
    /// extended with every zone and domain accumulator the previous table
    /// already carried. Never drops zone/domain coverage (the envelope
    /// solvers step against env-zone thermal/humidity accumulators
    /// regardless of which equipment currently declares them, e.g. after
    /// `clear_equipment`), and never reuses the previous accumulators'
    /// *values*: before the first step the table is pure layout.
    ///
    /// Fluid accumulators are the one exception to the monotonic rule: a
    /// loop no live equipment declares is dropped, not retained, so the
    /// table's fluid accumulators agree with the loop-type map
    /// [`Self::plan_roster_caches`] derives from the live declarations.
    fn rebuild_port_slots(declarations: &[PortDeclaration], previous: &PortSlots) -> PortSlots {
        let mut rebuilt = PortSlots::from_declarations(declarations);
        for acc in &previous.thermal {
            if !rebuilt.thermal.iter().any(|t| t.zone == acc.zone) {
                rebuilt.thermal.push(ThermalAccumulator::new(acc.zone));
            }
        }
        for acc in &previous.humidity {
            if !rebuilt.humidity.iter().any(|h| h.zone == acc.zone) {
                rebuilt.humidity.push(HumidityAccumulator::new(acc.zone));
            }
        }
        for acc in &previous.custom {
            if !rebuilt.custom.iter().any(|c| c.domain_id == acc.domain_id) {
                rebuilt.custom.push(CustomAccumulator::new(acc.domain_id));
            }
        }
        rebuilt
    }

    /// Post-step port-slot guard for equipment joining or replacing after
    /// stepping has begun.
    ///
    /// Before the first step every roster plan rebuilds the port-slot table
    /// from the prospective declarations, so every declaration is satisfied
    /// by construction. Once stepping has begun the port layout is fixed: a
    /// candidate may declare new `Thermal` and `Humidity` zones the
    /// environment carries and new non-conflicting `Fluid` loops, which the
    /// roster plan appends monotonically; an
    /// undeclared non-main electrical sub-bus, an undeclared `Custom` domain,
    /// a nonexistent zone, or a conflicting fluid type is rejected here,
    /// naming the equipment and the orphaned port.
    fn ensure_ports_satisfied(
        &self,
        eq: &dyn Equipment,
        env_zone_ids: &HashSet<ZoneId>,
    ) -> Result<()> {
        self.ports
            .plan_extension(eq.ports(), env_zone_ids, self.fluid_solver.loop_types())
            .map(|_| ())
            .map_err(|err| {
                HaresError::Equipment(format!("equipment '{}' {err}", eq.descriptor().name))
            })
    }

    pub(super) fn zone_names(&self) -> Vec<(ZoneId, String)> {
        self.zone_labels
            .entries()
            .iter()
            .map(|entry| (entry.id, entry.label.clone()))
            .collect()
    }

    /// Per-zone declared manifold setpoints aligned to the environment's
    /// zone order, used as a fallback output chain when no serving equipment
    /// publishes a thermostat state.
    fn zone_column_meta(
        &self,
        zone_names: &[(ZoneId, String)],
        conditioned_floor_areas: &[(ZoneId, f64)],
    ) -> Vec<hares_output::recording::ZoneColumnMeta> {
        let building_zones = &self.blueprint.building.zones;
        self.latest_env
            .zones
            .iter()
            .enumerate()
            .map(|(idx, zone)| {
                let building_zone = building_zones.get(idx);
                hares_output::recording::ZoneColumnMeta {
                    zone_id: zone.id,
                    label: zone_names
                        .iter()
                        .find(|(id, _)| *id == zone.id)
                        .map(|(_, label)| label.clone())
                        .unwrap_or_else(|| format!("Zone_{}", zone.id.0)),
                    conditioned_floor_area_m2: conditioned_floor_areas
                        .iter()
                        .find(|(id, _)| *id == zone.id)
                        .map(|(_, area)| *area)
                        .unwrap_or(0.0),
                    heating_setpoint_c: building_zone.and_then(|bz| bz.heating_setpoint_c),
                    cooling_setpoint_c: building_zone.and_then(|bz| bz.cooling_setpoint_c),
                }
            })
            .collect()
    }

    /// Per-zone conditioned floor-area weights aligned to the environment's
    /// zone order, zero for any zone excluded from the area-weighted indoor
    /// temperature summary.
    fn conditioned_floor_areas(&self) -> Vec<(ZoneId, f64)> {
        let building_zones = &self.blueprint.building.zones;
        self.latest_env
            .zones
            .iter()
            .enumerate()
            .map(|(idx, zone)| {
                let area = building_zones
                    .get(idx)
                    .filter(|bz| bz.is_conditioned())
                    .and_then(|bz| bz.floor_area_m2)
                    .unwrap_or(0.0);
                (zone.id, area)
            })
            .collect()
    }

    /// Roster-frozen zone metadata shared by the catalogue and the live
    /// metrics plan. The prospective equipment slice, not the previously
    /// installed roster, determines HVAC service and setpoint axes during a
    /// mid-run change.
    fn zone_metric_specs(
        &self,
        equipment: &[&dyn Equipment],
        frozen_plan: Option<&hares_output::MetricsInputPlan>,
    ) -> Vec<hares_output::ZoneMetricSpec> {
        let zone_names = self.zone_names();
        let building_zones = &self.blueprint.building.zones;
        self.latest_env
            .zones
            .iter()
            .enumerate()
            .map(|(idx, zone)| {
                let building_zone = building_zones.get(idx);
                let zone_key = building_zone
                    .map(|bz| bz.key.0.clone())
                    .unwrap_or_else(|| format!("zone_{}", zone.id.0));
                let display_name = zone_names
                    .get(idx)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| zone_key.clone());
                let is_conditioned = building_zone.is_some_and(|bz| bz.is_conditioned());
                let floor_area_m2 = building_zone.and_then(|bz| bz.floor_area_m2).unwrap_or(0.0);
                let serves_zone = |eq: &dyn Equipment| {
                    let descriptor = eq.descriptor();
                    let binds_zone = descriptor.zone == Some(zone.id)
                        || eq.serves_hvac_zone(zone.id)
                        || matches!(
                            eq.zone_bindings(),
                            EquipmentZoneBindings::Many(zones) if zones.contains(&zone.id)
                        );
                    let hvac_end_use = descriptor.end_use == hares_types::EndUse::HVAC_HEATING
                        || descriptor.end_use == hares_types::EndUse::HVAC_COOLING
                        || eq.is_dual_mode_hvac();
                    (binds_zone, hvac_end_use)
                };
                let served_by_hvac = equipment
                    .iter()
                    .any(|eq| matches!(serves_zone(*eq), (true, true)));
                let multi_head = equipment
                    .iter()
                    .any(|eq| eq.is_dual_mode_hvac() && eq.serves_hvac_zone(zone.id))
                    || frozen_plan.is_some_and(|plan| {
                        plan.zone_inputs
                            .iter()
                            .any(|input| input.multi_head && input.zone_id == zone.id)
                    });
                let equipment_serves = |axis| {
                    equipment.iter().any(|eq| {
                        let (binds_zone, _) = serves_zone(*eq);
                        binds_zone && eq.thermostat_axes().is_some_and(|axes| axes.serves(axis))
                    })
                };
                let per_zone_setpoints = equipment
                    .iter()
                    .find_map(|eq| eq.per_zone_setpoints_c(zone.id));
                let has_heating_setpoint =
                    building_zone.and_then(|bz| bz.heating_setpoint_c).is_some()
                        || per_zone_setpoints.is_some_and(|(heating_c, _)| heating_c.is_finite())
                        || equipment_serves(ThermostatAxis::Heating);
                let has_cooling_setpoint =
                    building_zone.and_then(|bz| bz.cooling_setpoint_c).is_some()
                        || per_zone_setpoints.is_some_and(|(_, cooling_c)| cooling_c.is_finite())
                        || equipment_serves(ThermostatAxis::Cooling);
                hares_output::ZoneMetricSpec {
                    zone_key,
                    display_name,
                    zone_id: zone.id,
                    floor_area_m2,
                    is_conditioned,
                    served_by_hvac,
                    has_heating_setpoint,
                    has_cooling_setpoint,
                    multi_head,
                }
            })
            .collect()
    }

    /// The catalogue input for a prospective roster: every equipment's
    /// base name, instance override, id, typed end use and capabilities,
    /// fuel and typed telemetry declarations; the zone display names;
    /// every actor's registered name and typed declarations.
    fn catalogue_input(
        &self,
        equipment: &[&dyn Equipment],
        actors: &[&dyn Actor],
        zones: Vec<(ZoneId, String)>,
        buses: &[BusId],
        island_components: &[BusId],
    ) -> CatalogueInput {
        let multi_zone = self.thermal_solver.is_multi_zone();
        let doorways: Vec<String> = self
            .thermal_solver
            .config()
            .doorways
            .iter()
            .map(|doorway| doorway.connection_id.clone())
            .collect();
        let equipment_input = equipment
            .iter()
            .map(|eq| {
                let desc = eq.descriptor();
                hares_output::CatalogueEquipment {
                    name: desc.name.clone(),
                    instance_name: None,
                    id: desc.id,
                    fuel: desc.fuel,
                    end_use: desc.end_use.clone(),
                    declared_end_uses: {
                        let declared = eq.declared_end_uses();
                        if declared.len() == 1 && declared[0] == desc.end_use {
                            Vec::new()
                        } else {
                            declared.to_vec()
                        }
                    },
                    is_dual_mode_hvac: eq.is_dual_mode_hvac(),
                    core_capabilities: desc.core_capabilities,
                    telemetry: desc.telemetry_fields.clone(),
                    has_integrated_dc_pv: eq.has_integrated_dc_pv(),
                    publishes_declared_telemetry_columns: eq.publishes_declared_telemetry_columns(),
                }
            })
            .collect();
        let actor_input = actors
            .iter()
            .map(|a| hares_output::CatalogueActor {
                name: Arc::from(a.name()),
                output_variables: a.output_variables().to_vec(),
            })
            .collect();
        CatalogueInput {
            equipment: equipment_input,
            zones,
            zone_metrics: if multi_zone {
                let frozen_plan = self
                    .recording_started()
                    .then(|| self.metrics_calculator.as_ref().map(|c| c.plan()))
                    .flatten();
                self.zone_metric_specs(equipment, frozen_plan)
            } else {
                Vec::new()
            },
            actors: actor_input,
            buses: buses.to_vec(),
            island_components: island_components.to_vec(),
            has_immediate_transfer: equipment
                .iter()
                .any(|eq| eq.island_transfer().is_immediate()),
            multi_zone,
            doorways,
        }
    }

    /// Rejects an actor whose telemetry is not built (and sealed) from its
    /// declarations, or whose telemetry holds a key the declarations omit,
    /// naming the actor and the key. Runs at every registration and
    /// auto-registration, so no per-step check is needed.
    fn validate_actor_telemetry(actor: &dyn Actor) -> Result<()> {
        let declared: std::collections::HashSet<&str> = actor
            .output_variables()
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        match actor.telemetry() {
            None => {
                if declared.is_empty() {
                    Ok(())
                } else {
                    Err(HaresError::Control(format!(
                        "actor '{}' declares {} output variables but exposes no telemetry map; \
                         build it with Telemetry::from_fields(declared)",
                        actor.name(),
                        declared.len(),
                    )))
                }
            }
            Some(telemetry) => {
                let name = actor.name();
                if !telemetry.is_sealed() {
                    return Err(HaresError::Control(format!(
                        "actor '{name}' telemetry is not sealed: build it with \
                         Telemetry::from_fields(declared) so its keys are its declarations"
                    )));
                }
                let sealed = telemetry
                    .sealed_keys()
                    .expect("a sealed telemetry map has its key set");
                for key in sealed {
                    if !declared.contains(key.as_str()) {
                        return Err(HaresError::Control(format!(
                            "actor '{name}' telemetry holds undeclared key '{key}'; \
                             declare it in output_variables or drop it"
                        )));
                    }
                }
                for key in &declared {
                    if !sealed.contains(*key) {
                        return Err(HaresError::Control(format!(
                            "actor '{name}' declares output variable '{key}' but its \
                             telemetry does not hold it"
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    /// Derives every roster cache from the prospective `equipment` and
    /// `actors` without touching `self`. Every fallible decision of a
    /// roster change happens here: an actor that cannot act on the
    /// prospective equipment, an output-schema drift, a fluid-loop
    /// conflict, and the creation of the output recorder (which creates
    /// the output file).
    pub(super) fn plan_roster_caches(
        &self,
        equipment: &[&dyn Equipment],
        actors: &[&dyn Actor],
    ) -> Result<RosterPlan> {
        let prospective = actor_equipment(equipment);
        let primary_zone = self.thermal_solver.config().indoor_zone_id;
        let multi_zone = self.thermal_solver.is_multi_zone();
        let previous_fans =
            super::ventilation_roster::signature(&self.equipment_refs(), primary_zone, multi_zone);
        let prospective_fans =
            super::ventilation_roster::signature(equipment, primary_zone, multi_zone);
        let ventilation_roster = if previous_fans != prospective_fans {
            let update = super::ventilation_roster::update_for(
                &self.ventilation_baseline.roster,
                &prospective_fans,
                primary_zone,
            );
            self.thermal_solver
                .validate_ventilation_roster(&update)
                .map_err(|err| {
                    HaresError::Equipment(format!("live ventilation roster rejected: {err}"))
                })?;
            Some(update)
        } else {
            None
        };
        // Assembly retains its legacy unwired-tank allocation behavior. Every
        // later roster plan, including pre-step trait-object changes, must
        // keep each indirect tank coupled to a surviving boiler loop.
        if self.roster.roster_epoch > 0 {
            self.validate_surviving_indirect_tanks(equipment)?;
        }
        for actor in actors {
            actor.validate_equipment(&prospective)?;
        }
        let equipment_id_by_name: HashMap<String, EquipmentId> = equipment
            .iter()
            .map(|eq| {
                let desc = eq.descriptor();
                (desc.name.clone(), desc.id)
            })
            .collect();
        let ambient_locations = self
            .environment
            .plan_ambient_locations(equipment.iter().filter_map(|eq| eq.ambient_location()))?;
        for orientation in equipment.iter().flat_map(|eq| eq.pv_orientations()) {
            self.environment.check_pv_surface(orientation.surface_id)?;
        }
        let pv_roof_attachments: Vec<(u32, f64)> = equipment
            .iter()
            .flat_map(|eq| eq.pv_roof_attachments())
            .collect();
        self.environment
            .validate_pv_roof_coverage(&pv_roof_attachments)?;

        let mut declarations: Vec<PortDeclaration> = equipment
            .iter()
            .flat_map(|eq| eq.ports())
            .copied()
            .collect();
        if self.thermal_solver.is_multi_zone() {
            // Every modelled zone owns thermal and humidity accumulator slots
            // so occupancy shares and zone gains can target a floating room
            // with no equipment of its own.
            for zone in &self.latest_env.zones {
                declarations.push(PortDeclaration::thermal(zone.id));
                declarations.push(PortDeclaration::humidity(zone.id));
            }
        }
        let (port_plan, equipment_step_caches) = if self.clock.current_step == 0 {
            let fluid_loop_types = hares_envelope::fluid_solver::plan_loop_types(
                &hares_types::ports::fluid_loop_declarations(&declarations),
            )?;
            let tables = RebuildPortTables {
                ports: Self::rebuild_port_slots(&declarations, &self.ports),
                rollback_ports: Self::rebuild_port_slots(&declarations, &self.rollback_ports),
                fluid_loop_types,
            };
            let step_caches = super::step_scope::build_equipment_step_caches(
                equipment.iter().copied(),
                &tables.ports,
            );
            (RosterPortPlan::Rebuild(Box::new(tables)), step_caches)
        } else {
            let env_zone_ids: HashSet<ZoneId> =
                self.latest_env.zones.iter().map(|zone| zone.id).collect();
            // Plan the append-only extension on a staged copy of the live
            // layout: `extend_from_declarations` validates the allowlist and
            // appends the new slots to the staging copy, and the returned
            // extension is what commit applies identically to the live
            // `ports`, `rollback_ports`, and observe `port_snapshot_buf`.
            let mut staged_ports = self.ports.clone();
            let extension = staged_ports.extend_from_declarations(
                &declarations,
                &env_zone_ids,
                self.fluid_solver.loop_types(),
            )?;
            let fluid_loop_types = extension.merged_loop_types(self.fluid_solver.loop_types());
            let step_caches = super::step_scope::build_equipment_step_caches(
                equipment.iter().copied(),
                &staged_ports,
            );
            (
                RosterPortPlan::Extend {
                    extension,
                    fluid_loop_types,
                },
                step_caches,
            )
        };
        // An actor whose telemetry is not built from its declarations, or
        // whose telemetry holds a key the declarations omit, is rejected at
        // registration: no per-step check is needed.
        for &actor in actors {
            Self::validate_actor_telemetry(actor)?;
        }

        // The roster-frozen bus topology: every fallible placement rule is
        // decided here, before the catalogue and before the change commits,
        // so a rejected topology leaves the dwelling exactly as it was and
        // the catalogue's conditional per-bus columns know the declared
        // buses.
        let topology = bus_topology::build(equipment, &self.warned_empty_backed_buses)?;

        // The catalogue merges every source's typed declarations. Built at
        // every plan point (assembly, and again on an equipment mutation or
        // actor registration), readable from build on, before the first
        // step; a duplicate name or a contradicting aggregation fails the
        // change here.
        let zone_names = self.zone_names();
        let multi_zone = self.thermal_solver.is_multi_zone();
        let doorway_ids: Vec<String> = self
            .thermal_solver
            .config()
            .doorways
            .iter()
            .map(|doorway| doorway.connection_id.clone())
            .collect();
        let catalogue = Arc::new(
            build_catalogue(&self.catalogue_input(
                equipment,
                actors,
                zone_names.clone(),
                topology.topology.buses(),
                topology.topology.components(),
            ))
            .map_err(|err| HaresError::InvalidState(format!("output variable catalogue: {err}")))?,
        );

        let output = if self.reports.is_empty() && !self.sim_config.metrics {
            OutputCachesPlan::Disabled
        } else if !self.recording_started() {
            self.plan_fresh_schema(equipment, actors, &catalogue, &topology.topology)?
        } else {
            self.plan_frozen_update(equipment, actors, &catalogue, &topology.topology)?
        };

        // The freeze-time column index of the schema the zone columns
        // resolve against, rebuilt here (this is the plan builder; the step
        // path never sees one).
        let column_index = match &output {
            OutputCachesPlan::FreshSchema(fresh) => build_output_column_index(&fresh.union_schema),
            OutputCachesPlan::FrozenUpdate(frozen) => {
                build_output_column_index(&frozen.union_schema)
            }
            OutputCachesPlan::Disabled => build_output_column_index(&self.roster.union_schema),
        };
        let floor_areas = self.conditioned_floor_areas();
        let zone_meta = self.zone_column_meta(&zone_names, &floor_areas);
        let zones = build_zone_column_caches_with_meta(
            &self.latest_env.zones,
            &zone_meta,
            self.thermal_solver.config().indoor_zone_id,
            multi_zone,
            &doorway_ids,
            &column_index,
        );

        let joining_core_outputs = equipment
            .iter()
            .map(|eq| eq.descriptor().id)
            .zip(equipment)
            .filter(|(id, _)| !self.latest_env.equipment_core.contains_key(id))
            .map(|(id, eq)| (id, eq.core_output().clone()))
            .collect();
        let joining_telemetry = equipment
            .iter()
            .filter(|eq| {
                !self
                    .latest_env
                    .equipment_telemetry
                    .contains_key(&eq.descriptor().name)
            })
            .map(|eq| (eq.descriptor().name.clone(), eq.telemetry().clone()))
            .collect();

        // The invariant-read caches are aligned to the equipment-vector order
        // `check_step_invariants` scans, not to the stage-rank execution order.
        let invariant_reads = build_invariant_read_caches(equipment, self.tank_node_keys.len());

        // An immediate island transfer must complete within one timestep:
        // the declared switchover delay is checked against the run's
        // timestep here, before the change commits, so a rejected transfer
        // leaves the dwelling exactly as it was.
        let dt_ms = self.sim_config.time_res.num_milliseconds() as f64;
        for eq in equipment {
            eq.island_transfer()
                .first_step_energized_fraction(dt_ms)
                .map_err(|err| {
                    HaresError::Equipment(format!("equipment '{}': {err}", eq.descriptor().name))
                })?;
        }

        // The overlap-only crankcase companion interlock is planned together
        // with the sequential-allocation plan it orders: cooling groups on an
        // overlapping pair's zone must run ahead of heating groups so the
        // cooler's delivered compressor RTF is available to its paired heater.
        let companion = super::companion_interlock::build(equipment)?;
        let sequential_hvac =
            super::sequential_hvac::build(equipment, &companion.cooling_first_zones)?;
        let equipment_execution_order =
            super::companion_interlock::order_equipment(equipment, &companion, &sequential_hvac);

        Ok(RosterPlan {
            ventilation_roster,
            equipment_id_by_name,
            dispatch_targets: compute_equipment_dispatch_targets(equipment),
            ambient_locations,
            port_plan,
            equipment_step_caches,
            equipment_execution_order,
            is_indoor_hvac: equipment
                .iter()
                .map(|eq| {
                    let desc = eq.descriptor();
                    let indoor_zone_id = self.thermal_solver.config().indoor_zone_id;
                    let serves_indoor_hvac = desc.end_use.is_hvac() || eq.is_dual_mode_hvac();
                    let binds_multi_zone = matches!(
                        eq.zone_bindings(),
                        EquipmentZoneBindings::Many(zones) if !zones.is_empty()
                    );
                    desc.stage == ExecutionStage::Thermal
                        && serves_indoor_hvac
                        && (desc.zone == Some(indoor_zone_id)
                            || eq.serves_hvac_zone(indoor_zone_id)
                            || binds_multi_zone)
                })
                .collect(),
            equipment_ids: equipment.iter().map(|eq| eq.descriptor().id).collect(),
            joining_core_outputs,
            joining_telemetry,
            zones,
            output,
            catalogue,
            invariant_reads,
            has_dc_coupled_pv: equipment.iter().any(|eq| eq.has_integrated_dc_pv()),
            has_bypass_battery: equipment.iter().any(|eq| eq.bypass_mode()),
            has_immediate_transfer: equipment
                .iter()
                .any(|eq| eq.island_transfer().is_immediate()),
            bus_topology: topology.topology,
            sequential_hvac,
            paired_hp_cooler_for_heater: companion.cooler_for_heater,
            paired_hp_heater_for_cooler: companion.heater_for_cooler,
            empty_backed_bus_warnings: topology.empty_backed_bus_warnings,
            warned_empty_backed_buses: topology.warned_empty_backed_buses,
        })
    }

    /// The output schemas rebuilt for the prospective roster from its
    /// catalogue — the union schema the bindings bind against, and one
    /// schema per report — the row plan and producer bindings frozen from
    /// them, and one recorder per report. Creating the recorders is the
    /// plan's last fallible step, and each recorder's freeze-time checks
    /// (the existing-target and parent-directory checks of its file
    /// destination) run here, before the first step.
    fn plan_fresh_schema(
        &self,
        equipment: &[&dyn Equipment],
        actors: &[&dyn Actor],
        catalogue: &Catalogue,
        topology: &bus_topology::BusTopology,
    ) -> Result<OutputCachesPlan> {
        // Every report's selection resolves against the catalogue first:
        // the variables each report records, in its own column order. The
        // diagnostics request appends the catalogue's diagnostics block to
        // every report's columns as a suffix (the block is contiguous
        // last in the report's schema, after the selection's own slots).
        let diagnostics_names = self
            .diagnostics
            .then(|| {
                resolve_selection(&Selection::Diagnostics, catalogue)
                    .map_err(|err| HaresError::Dwelling(err.to_string()))
            })
            .transpose()?;
        let resolved: Vec<Vec<String>> = self
            .reports
            .iter()
            .map(|report| {
                let mut names = resolve_selection(&report.selection, catalogue)
                    .map_err(|err| HaresError::Dwelling(err.to_string()))?;
                if let Some(block) = &diagnostics_names {
                    names.extend(block.iter().cloned());
                }
                Ok(names)
            })
            .collect::<Result<_>>()?;
        // The union surface: every selected variable once, first-seen
        // across the reports in `reports` order, each report's resolved
        // names in its own order inside its report. The producer bindings
        // bind against it; each report reads its own columns out of the
        // union row through its projection.
        //
        // When the run requests metrics, the union is instead the row
        // plan's full declared surface: every catalogue variable the
        // producers can produce (the diagnostics block appended when the
        // run requests it), whatever the reports select. The metrics'
        // inputs resolve from that producer surface, so every metric
        // computes identically at every verbosity and with no report at
        // all; the reports project their own columns out of the full row
        // unchanged. A run that does not request metrics uses the reports'
        // union plus any explicit producer-only dependencies below.
        let mut union: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for names in &resolved {
            for name in names {
                if seen.insert(name.clone()) {
                    union.push(name.clone());
                }
            }
        }
        // A hybrid's Battery and PV aggregates form one balanced producer:
        // recording either value requires the other counterpart even when a
        // named report does not project it. Keep both in the hidden union so
        // a fresh single-end-use selection is not mistaken for a frozen
        // schema that never had the balancing producer.
        if !self.sim_config.metrics && equipment.iter().any(|eq| eq.has_integrated_dc_pv()) {
            let battery = hares_output::end_use_electric_power_column(&EndUse::BATTERY);
            let pv = hares_output::end_use_electric_power_column(&EndUse::PV);
            if seen.contains(&battery) && seen.insert(pv.clone()) {
                union.push(pv.clone());
            }
            if seen.contains(&pv) && seen.insert(battery.clone()) {
                union.push(battery);
            }
        }
        if self.sim_config.metrics {
            union = catalogue
                .variables_at_verbosity(u8::MAX)
                .into_iter()
                .map(|def| def.name.to_string())
                .collect();
            if let Some(block) = &diagnostics_names {
                union.extend(block.iter().cloned());
            }
        }
        let union_schema = build_schema_for_columns(catalogue, &union);
        let union_schema = enrich_schema_with_telemetry_units(union_schema, equipment, catalogue);
        let expected_columns: std::collections::HashSet<String> = union.into_iter().collect();

        // One row plan: the union of every report's selected variables
        // mapped to producer slots, one projection per report.
        let name_slots: HashMap<&str, usize> = union_schema
            .fields()
            .iter()
            .skip(1)
            .enumerate()
            .map(|(slot, field)| (field.name().as_str(), slot))
            .collect();
        let projections: Vec<Vec<usize>> = resolved
            .iter()
            .map(|names| {
                names
                    .iter()
                    .map(|name| {
                        name_slots.get(name.as_str()).copied().unwrap_or_else(|| {
                            panic!(
                                "report column '{name}' resolved against the catalogue \
                                 is absent from the union schema"
                            )
                        })
                    })
                    .collect()
            })
            .collect();
        // The union schema's value columns' declared units ride the plan:
        // the write converts each producer's SI value once.
        let units = schema_column_units(&union_schema);
        let row_plan = RowPlan::from_resolved_projections(
            union_schema.fields().len().saturating_sub(1),
            units,
            projections,
        );

        // The producer bindings, against the union schema: one freeze-time
        // column index resolves the bindings and the envelope gain columns
        // beside them. The caller's zone-column caches rebuild the same
        // index against the same schema after this returns.
        let column_index = build_output_column_index(&union_schema);
        let bindings = build_output_row_bindings(
            &union_schema,
            &column_index,
            equipment,
            &actor_telemetry_views(actors),
            &expected_columns,
            topology.buses(),
            topology.components(),
            self.thermal_solver.is_multi_zone(),
        )?;
        let envelope_columns = build_envelope_columns(&column_index);

        // One recorder per report, each with its own schema: a verbosity
        // selection's schema is the catalogue's schema at that tier; a
        // named or pattern selection's schema spans its resolved columns.
        let mut recorders: Vec<StreamingRecorder> = self
            .reports
            .iter()
            .zip(&resolved)
            .map(|(report, names)| {
                let schema = match &report.selection {
                    Selection::Verbosity(verbosity) => {
                        build_schema_from_catalogue(catalogue, *verbosity, self.diagnostics)
                    }
                    Selection::Diagnostics => build_schema_for_diagnostics(catalogue),
                    Selection::Named(_) | Selection::Pattern(_) => {
                        build_schema_for_columns(catalogue, names)
                    }
                };
                let schema = enrich_schema_with_telemetry_units(schema, equipment, catalogue);
                // The run's site offset joins the catalogue digest in the
                // schema metadata: the one key the builders cannot know,
                // the sign that recovers an instant from the Time column's
                // naive local wall clock.
                let mut metadata = (*schema.metadata()).clone();
                metadata.insert(
                    "hares:utc_offset_s".to_string(),
                    i64::from(self.utc_offset_s).to_string(),
                );
                let schema = schema.with_metadata(metadata);
                StreamingRecorder::new(schema, self.output_chunk_size, report.destination.clone())
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| HaresError::Io(format!("output recorder init failed: {err}")))?;

        // The run metrics' one path: when the run requests them, a fixed
        // metrics input plan resolves the metrics' columns against the
        // producer surface (the row plan's full declared surface, built
        // above), and the accumulator is fed per step from the row plan's
        // producer slots. A plan that cannot resolve fails the freeze
        // (the run's numbers are either computed or the run is refused);
        // a run without the request builds no plan and no accumulator and
        // pays nothing.
        let metrics_calculator =
            self.build_metrics_calculator(equipment, &union_schema, catalogue)?;
        // An attached batch callback survives the rebuild: the dwelling
        // holds the attachment and hands a clone to the named report's
        // fresh recorder (the recorders are in `reports` order).
        if let Some(attachment) = &self.attached_callback {
            let report_index = self
                .reports
                .iter()
                .position(|spec| spec.name == attachment.report());
            if let Some(recorder) = report_index.and_then(|index| recorders.get_mut(index)) {
                recorder.attach_callback(attachment.clone());
            }
        }
        let frozen_catalogue_digest =
            (!recorders.is_empty()).then(|| crate::result::catalogue_digest_bytes(catalogue));
        Ok(OutputCachesPlan::FreshSchema(Box::new(FreshOutputCaches {
            recorders,
            frozen_catalogue_digest,
            row_plan,
            bindings,
            hybrid_at_report_freeze: equipment.iter().any(|eq| eq.has_integrated_dc_pv()),
            envelope_columns,
            union_schema,
            expected_columns,
            metrics_calculator,
        })))
    }

    /// Plans a frozen-schema roster change: the reports keep their frozen
    /// schemas and projections, the hidden union producer row appends the
    /// catalogue fields the prospective roster introduced when the run
    /// requested metrics, the producer bindings rebuild against the extended
    /// union schema, and the metrics calculator evolves onto the rebuilt
    /// input plan. Everything is staged here, side-effect free; a failure
    /// leaves the live plan, schema, bindings and calculator untouched.
    fn plan_frozen_update(
        &self,
        equipment: &[&dyn Equipment],
        actors: &[&dyn Actor],
        catalogue: &Catalogue,
        topology: &bus_topology::BusTopology,
    ) -> Result<OutputCachesPlan> {
        let old_schema = &self.roster.union_schema;
        let old_expected = &self.roster.expected_columns;
        let mut union_schema = old_schema.clone();
        let mut expected_columns = old_expected.clone();
        let mut row_plan = self.roster.row_plan.clone();

        if self.sim_config.metrics {
            let mut target: Vec<String> = catalogue
                .variables_at_verbosity(u8::MAX)
                .into_iter()
                .map(|def| def.name.to_string())
                .collect();
            if self.diagnostics {
                target.extend(
                    resolve_selection(&Selection::Diagnostics, catalogue)
                        .map_err(|err| HaresError::Dwelling(err.to_string()))?,
                );
            }
            let mut seen: HashSet<String> = old_schema
                .fields()
                .iter()
                .skip(1)
                .map(|field| field.name().clone())
                .collect();
            let appended: Vec<String> = target
                .into_iter()
                .filter(|name| seen.insert(name.clone()))
                .collect();
            if !appended.is_empty() {
                union_schema = extend_union_schema(old_schema, &appended, equipment, catalogue);
                let old_slots = row_plan.slots();
                let new_units: Vec<hares_types::Unit> = schema_column_units(&union_schema)
                    .into_iter()
                    .skip(old_slots)
                    .collect();
                row_plan.extend_hidden_columns(new_units);
                expected_columns.extend(appended);
            }
        }

        let column_index = build_output_column_index(&union_schema);
        let bindings = build_output_row_bindings(
            &union_schema,
            &column_index,
            equipment,
            &actor_telemetry_views(actors),
            &expected_columns,
            topology.buses(),
            topology.components(),
            self.thermal_solver.is_multi_zone(),
        )?;
        let metrics_calculator = match self.metrics_calculator.as_ref() {
            Some(calculator) => {
                match self.metrics_input_plan(
                    equipment,
                    &union_schema,
                    catalogue,
                    Some(calculator.plan()),
                )? {
                    Some(plan) => Some(calculator.evolve_plan(plan).map_err(|err| {
                        HaresError::InvalidState(format!("metrics plan evolution failed: {err}"))
                    })?),
                    None => None,
                }
            }
            None => self.build_metrics_calculator(equipment, &union_schema, catalogue)?,
        };
        Ok(OutputCachesPlan::FrozenUpdate(Box::new(
            FrozenOutputCaches {
                row_plan,
                bindings,
                union_schema,
                expected_columns,
                metrics_calculator,
            },
        )))
    }

    /// Builds the metrics input plan against `union_schema` and `catalogue`
    /// when the run requested metrics, or `None` when it did not.
    fn metrics_input_plan(
        &self,
        equipment: &[&dyn Equipment],
        union_schema: &Schema,
        catalogue: &Catalogue,
        frozen_plan: Option<&hares_output::MetricsInputPlan>,
    ) -> Result<Option<hares_output::MetricsInputPlan>> {
        if !self.sim_config.metrics {
            return Ok(None);
        }
        let available: Vec<String> = union_schema
            .fields()
            .iter()
            .skip(1)
            .map(|f| f.name().clone())
            .collect();
        let plan = if self.thermal_solver.is_multi_zone() {
            let specs = self.zone_metric_specs(equipment, frozen_plan);
            hares_output::MetricsInputPlan::build_with_zones(
                &available,
                &self.sim_config,
                catalogue.equipment_declared_end_uses(),
                &specs,
            )
        } else {
            hares_output::MetricsInputPlan::build(
                &available,
                &self.sim_config,
                catalogue.equipment_declared_end_uses(),
            )
        }
        .map_err(|err| {
            HaresError::InvalidState(format!("metrics calculator init failed: {err}"))
        })?;
        Ok(Some(plan))
    }

    /// Builds a fresh metrics accumulator against `union_schema` and
    /// `catalogue` when the run requested metrics, or `None` when it did not.
    pub(super) fn build_metrics_calculator(
        &self,
        equipment: &[&dyn Equipment],
        union_schema: &Schema,
        catalogue: &Catalogue,
    ) -> Result<Option<MetricsCalculator>> {
        let Some(plan) = self.metrics_input_plan(equipment, union_schema, catalogue, None)? else {
            return Ok(None);
        };
        let time_res_secs = self.sim_config.time_res_secs_u32().map_err(|err| {
            HaresError::InvalidState(format!("metrics calculator time resolution: {err}"))
        })?;
        Ok(Some(
            MetricsCalculator::new(plan, time_res_secs, &self.sim_config).map_err(|err| {
                HaresError::InvalidState(format!("metrics calculator init failed: {err}"))
            })?,
        ))
    }

    /// Installs a plan computed by [`Self::plan_roster_caches`]. Every
    /// fallible decision, and every read of equipment output, already
    /// happened in the plan, so nothing here decides: the PV reconciliation
    /// reads the equipment's orientation and attachment accessors and
    /// applies the surfaces the plan preflighted (asserting that preflight
    /// rather than repeating it), and the only actor code it runs is the
    /// name accessor and [`Actor::resolve_equipment_id`], which must not
    /// panic. Every entrance commits its new equipment and actor rosters
    /// immediately before calling this.
    pub(super) fn install_roster_caches(&mut self, plan: RosterPlan) {
        self.roster.roster_epoch = self
            .roster
            .roster_epoch
            .checked_add(1)
            .expect("roster epoch overflow is unreachable in a simulation");
        if let Some(update) = plan.ventilation_roster {
            self.declared_ventilation_roster = update;
            self.thermal_solver
                .apply_ventilation_roster_ref(&self.declared_ventilation_roster)
                .expect("roster planning preflighted the live ventilation roster update");
        }
        // Every roster change funnels here (add, remove, replace, actor
        // changes, the assembly install). The step path's persistent
        // stage-rank scratch (`stepped_stage_ranks`) is deliberately NOT
        // part of the plan and is not cleared here: the scratch is
        // write-only within a step and re-derived before every read (the
        // next step's equipment phase clears it before its first push),
        // so no rank recorded under the departing roster can reach the
        // stage-ordering check under the new one. Clearing here would
        // not strengthen that guarantee, and the roster changes that
        // arrive mid-run keep the buffer's capacity warm.
        // Stage tables belong to the live equipment roster, not merely to
        // the population assembled initially. This single choke point covers
        // removal, end-use removal, and clearing; replacements explicitly
        // drop the old table above because their reused name stays live.
        self.hvac_stage_tables
            .retain(|name, _| plan.equipment_id_by_name.contains_key(name));
        self.multi_head_stage_tables
            .retain(|name, _| plan.equipment_id_by_name.contains_key(name));
        self.setpoints_reconciled_by_equipment
            .retain(|name, _| plan.equipment_id_by_name.contains_key(name));
        self.equipment_id_by_name = plan.equipment_id_by_name;
        self.roster.catalogue = plan.catalogue;
        self.roster.has_dc_coupled_pv = plan.has_dc_coupled_pv;
        self.roster.has_bypass_battery = plan.has_bypass_battery;
        self.roster.has_immediate_transfer = plan.has_immediate_transfer;
        self.roster.has_sub_buses = plan.bus_topology.has_sub_buses();
        let previous_energization = self
            .roster
            .bus_topology
            .energization_sources(&self.roster.equipment_ids);
        self.roster.bus_topology = plan.bus_topology;
        let current_energization = self
            .roster
            .bus_topology
            .energization_sources(&plan.equipment_ids);
        self.sync_grid_sub_buses_with_topology();
        self.reconcile_retained_island_claims(&previous_energization, &current_energization);
        // The retained solve and its component breakdown must describe the
        // same topology a checkpoint writes. A departed bus cannot remain
        // in the aggregate while its per-bus entry is gone; unchanged bus
        // sets keep the previous solve on bits.
        self.electrical_solver
            .retain_buses(self.roster.bus_topology.buses());
        super::step_pipeline::refresh_island_component_imbalance(self);
        self.warned_empty_backed_buses = plan.warned_empty_backed_buses;
        for warning in plan.empty_backed_bus_warnings {
            self.warnings.push_warning(warning);
        }
        // Every actor's equipment binding goes stale on any identity change
        // (a replacement receives a new never-reused id, and an actor
        // registered before its equipment existed had no binding), and a
        // stale binding silently reads the old id's core output.
        let id_by_name = &self.equipment_id_by_name;
        let equipment_refs: Vec<&dyn Equipment> =
            self.equipment.iter().map(|eq| eq.as_ref()).collect();
        let equipment = actor_equipment(&equipment_refs);
        for actor in &mut self.actors {
            actor.resolve_equipment_id(id_by_name);
            actor.resolve_equipment(&equipment);
        }
        // One timing slot per registered actor, in the live actor order the
        // scheduler's slots index into; totals restart with the roster.
        #[cfg(feature = "profiling")]
        {
            self.actor_timings = ActorTimings::new(self.actors.iter().map(|a| Arc::from(a.name())));
        }
        self.roster.equipment_execution_order = plan.equipment_execution_order;
        self.roster.is_indoor_hvac = plan.is_indoor_hvac;
        self.roster.sequential_hvac = plan.sequential_hvac;
        self.roster.paired_hp_cooler_for_heater = plan.paired_hp_cooler_for_heater;
        self.roster.paired_hp_heater_for_cooler = plan.paired_hp_heater_for_cooler;
        // A heater left without a paired cooler has no producer that can
        // refresh an input armed by an aborted step. Clear it at this
        // between-steps boundary; surviving pairs refresh before the heater's
        // next step.
        for (idx, eq) in self.equipment.iter_mut().enumerate() {
            if self.roster.paired_hp_cooler_for_heater[idx].is_none() {
                eq.set_companion_compressor_rtf(0.0);
            }
        }
        let delivery_scales = self
            .roster
            .sequential_hvac
            .delivery_scales(self.equipment.len());
        self.solver_feedback_actor
            .set_sequential_delivery_scales(delivery_scales);
        self.apply_sequential_allocation_mode();
        // Each surviving equipment carries its failure streak across the
        // change (an entering one has failed no step yet), and the
        // latest-step failure flags clear.
        let streak_by_id: HashMap<EquipmentId, u32> = self
            .roster
            .equipment_ids
            .iter()
            .copied()
            .zip(self.consecutive_step_failures.iter().copied())
            .collect();
        self.consecutive_step_failures = plan
            .equipment_ids
            .iter()
            .map(|id| streak_by_id.get(id).copied().unwrap_or(0))
            .collect();
        self.step_failed = vec![false; plan.equipment_ids.len()];
        self.roster.equipment_ids = plan.equipment_ids;
        self.roster.invariant_reads = plan.invariant_reads;
        self.roster.equipment_step_caches = plan.equipment_step_caches;
        // The environment snapshot follows the roster at once: removed
        // equipment leaves it, and joining equipment is seeded with its own
        // current core output (identical to what the end-of-step snapshot
        // will write) so actors reading it are not blind for the joining
        // step. Both boundaries that can change the live snapshot maps
        // (`install_roster_caches` for mid-run roster changes and
        // `load_checkpoint` for checkpoint restore) share
        // `retain_live_equipment_snapshots`, since the step path no longer
        // repeats filtering or capacity reservation each step.
        self.retain_live_equipment_snapshots();
        self.latest_env
            .equipment_core
            .extend(plan.joining_core_outputs);
        self.latest_env
            .equipment_telemetry
            .extend(plan.joining_telemetry);
        self.solver_feedback_actor
            .set_dispatch_targets(plan.dispatch_targets);
        self.environment
            .install_ambient_locations(plan.ambient_locations);
        match plan.port_plan {
            RosterPortPlan::Rebuild(tables) => {
                self.ports = tables.ports;
                self.rollback_ports = tables.rollback_ports;
                // Keep the observe build's step-start port snapshot on the
                // same layout from the start so its first fill never pays the
                // buffers' capacity allocation.
                #[cfg(feature = "observe")]
                self.port_snapshot_buf.copy_into(&self.ports);
                self.fluid_solver
                    .install_loop_types(tables.fluid_loop_types);
            }
            RosterPortPlan::Extend {
                extension,
                fluid_loop_types,
            } => {
                extension.apply_to(&mut self.ports);
                extension.apply_to(&mut self.rollback_ports);
                #[cfg(feature = "observe")]
                extension.apply_to(&mut self.port_snapshot_buf);
                if !extension.is_empty() {
                    self.fluid_solver.install_loop_types(fluid_loop_types);
                }
            }
        }
        self.roster.zone_temp_scratch = plan
            .zones
            .sorted_zone_ids
            .iter()
            .map(|&z| (z, 0.0))
            .collect();
        self.roster.recording.zones = plan.zones;

        match plan.output {
            OutputCachesPlan::Disabled => {
                self.metrics_calculator = None;
                self.roster.frozen_catalogue_digest = None;
            }
            OutputCachesPlan::FrozenUpdate(frozen) => {
                self.metrics_calculator = frozen.metrics_calculator;
                self.roster.row_plan = frozen.row_plan;
                self.roster.recording.bindings = frozen.bindings;
                self.roster.recording.install_projections(
                    &self.roster.row_plan,
                    self.roster.hybrid_at_report_freeze,
                );
                self.roster.union_schema = frozen.union_schema;
                self.roster.expected_columns = frozen.expected_columns;
            }
            OutputCachesPlan::FreshSchema(fresh) => {
                self.recorders = fresh.recorders;
                self.roster.frozen_catalogue_digest = fresh.frozen_catalogue_digest;
                self.metrics_calculator = fresh.metrics_calculator;
                self.roster.row_plan = fresh.row_plan;
                self.roster.hybrid_at_report_freeze = fresh.hybrid_at_report_freeze;
                self.roster.recording.bindings = fresh.bindings;
                self.roster.recording.install_projections(
                    &self.roster.row_plan,
                    self.roster.hybrid_at_report_freeze,
                );
                self.roster.union_schema = fresh.union_schema;
                self.roster.expected_columns = fresh.expected_columns;
                self.roster.recording.envelope_columns = fresh.envelope_columns;
                #[cfg(feature = "observe")]
                self.log_output_keys_without_columns();
            }
        }
        // The environment's PV surfaces and roof shading follow the live
        // roster, so a removed, replaced, or reoriented panel's old
        // orientation surface and its old roof shading leave with it, and
        // the solar override contract and per-step irradiance work stay
        // with the equipment that reads them. This is the one choke point
        // every equipment and actor change funnels through, so a new
        // mutation cannot forget it.
        self.reconcile_pv_environment();
        // Build the actor execution plan now so the first step after a live
        // roster change reuses it instead of allocating on the step path.
        let _ = self.scheduler.build();
    }

    /// Re-applies the roster-frozen sequential-allocation mode to every
    /// equipment: a sequential group member uses ideal-capacity control at
    /// every timestep length, and every other unit clears the transient flag.
    /// Called at every roster freeze and after a checkpoint restore, since the
    /// mode is transient and `Equipment::load_state` clears it.
    pub(super) fn apply_sequential_allocation_mode(&mut self) {
        for (idx, eq) in self.equipment.iter_mut().enumerate() {
            let sequential = self.roster.sequential_hvac.group_of(idx).is_some();
            eq.set_sequential_allocation_mode(sequential);
        }
    }

    /// Keep the environment view aligned with the declared topology. A newly
    /// declared bus follows the main bus until the next step resolves its
    /// source; surviving buses retain their committed state and departed buses
    /// disappear.
    pub(super) fn sync_grid_sub_buses_with_topology(&mut self) {
        self.latest_env
            .grid
            .sub_buses
            .retain(|sub| self.roster.bus_topology.contains_bus(sub.bus_id));
        for &bus in self.roster.bus_topology.buses() {
            if !bus.is_main() && self.latest_env.grid.sub_bus(bus).is_none() {
                self.latest_env
                    .grid
                    .set_sub_bus(hares_types::SubBusGridState::new(bus));
            }
        }
    }

    /// Reconcile the retained grid against a roster change. A bus whose
    /// energization contract changed (the equipment ids along its backing and
    /// bypass-input chain, so a removed or replaced source, or a re-coupled
    /// input) can no longer trust its retained island claim and is cleared
    /// when no surviving source or live input still energizes it. A bus whose
    /// contract is unchanged keeps its retained step, so ordinary depletion
    /// still collapses only on the next step.
    pub(super) fn reconcile_retained_island_claims(
        &mut self,
        previous: &[(BusId, Vec<EquipmentId>)],
        current: &[(BusId, Vec<EquipmentId>)],
    ) {
        if !self.latest_env.grid.grid_outage() {
            return;
        }
        // Top-down so a bypass output bus reads its input's reconciled state.
        let order: Vec<BusId> = self.roster.bus_topology.buses_top_down().to_vec();
        for bus in order {
            let Some((_, sources)) = current.iter().find(|(b, _)| *b == bus) else {
                continue;
            };
            let unchanged = previous
                .iter()
                .any(|(prev_bus, prev_sources)| prev_bus == &bus && prev_sources == sources);
            if unchanged
                || self.preserve_retained_bypass_state(bus)
                || self.island_still_energizable(bus)
            {
                continue;
            }
            self.de_energize_reconciled_bus(bus);
        }
    }

    /// Preserve an already-live bypass bus's retained energization across a
    /// changed chain. A live input passes through its isolation state, so a
    /// nested output cannot keep following a dead MAIN after its input becomes
    /// an island. A dead input opens the switch when the bus's own source
    /// remains available. Previously dead buses are never energized here.
    fn preserve_retained_bypass_state(&mut self, bus: BusId) -> bool {
        let Some(input) = self.roster.bus_topology.bypass_input(bus) else {
            return false;
        };
        let Some(sub) = self.latest_env.grid.sub_bus(bus).copied() else {
            return false;
        };
        if sub.island_bus_voltage_pu.is_none() || sub.energized_fraction <= 0.0 {
            return false;
        }
        if self.latest_env.grid.bus_energized(input) {
            let input_isolated = self
                .latest_env
                .grid
                .sub_bus(input)
                .is_some_and(|input| input.isolated_from_main);
            if sub.isolated_from_main != input_isolated {
                self.latest_env
                    .grid
                    .set_sub_bus(hares_types::SubBusGridState {
                        isolated_from_main: input_isolated,
                        ..sub
                    });
            }
            return true;
        }
        if sub.isolated_from_main
            || !self
                .roster
                .bus_topology
                .backing_source(bus)
                .is_some_and(|idx| self.equipment[idx].island_source_available())
        {
            return false;
        }
        self.latest_env
            .grid
            .set_sub_bus(hares_types::SubBusGridState {
                isolated_from_main: true,
                ..sub
            });
        true
    }

    /// Whether `bus` has a surviving source or live bypass input that still
    /// energizes it under the current topology and the reconciled grid.
    fn island_still_energizable(&self, bus: BusId) -> bool {
        if bus.is_main() {
            return self
                .roster
                .bus_topology
                .main_sources()
                .iter()
                .any(|&idx| self.equipment[idx].island_source_available());
        }
        let input_live = self
            .roster
            .bus_topology
            .bypass_input(bus)
            .is_some_and(|input| self.latest_env.grid.bus_energized(input));
        let source_live = self
            .roster
            .bus_topology
            .backing_source(bus)
            .is_some_and(|idx| self.equipment[idx].island_source_available());
        input_live || source_live
    }

    /// Write the de-energized state a step would resolve for `bus`: no island
    /// voltage, zero energized fraction, and isolated from the main bus when it
    /// has a bypass input (the switch opens) or does not follow MAIN.
    fn de_energize_reconciled_bus(&mut self, bus: BusId) {
        if bus.is_main() {
            self.latest_env.grid.island_bus_voltage_pu = None;
            self.latest_env.grid.main_energized_fraction = 0.0;
            return;
        }
        let isolated = self.roster.bus_topology.bypass_input(bus).is_some()
            || !self.roster.bus_topology.follows_main(bus);
        self.latest_env
            .grid
            .set_sub_bus(hares_types::SubBusGridState {
                bus_id: bus,
                island_bus_voltage_pu: None,
                energized_fraction: 0.0,
                isolated_from_main: isolated,
            });
    }

    /// Filters `latest_env.equipment_core` and `latest_env.equipment_telemetry`
    /// to the live roster (preserving the synthetic `HumiditySolver` entry) and
    /// reserves capacity for the live roster so end-of-step snapshot inserts do
    /// not rehash.
    pub(super) fn retain_live_equipment_snapshots(&mut self) {
        retain_live_snapshots(
            &mut self.latest_env.equipment_core,
            &mut self.latest_env.equipment_telemetry,
            &self.roster.equipment_ids,
            &self.equipment_id_by_name,
            self.equipment.len(),
        );
    }

    /// Reports output-scoped telemetry keys that have no output column, so
    /// operators can audit coverage: a key marked `scope: output` that no
    /// equipment publishes to a visible column is silently absent from
    /// output. Not necessarily a bug (the publishing equipment may be
    /// absent, or the verbosity too low).
    #[cfg(feature = "observe")]
    fn log_output_keys_without_columns(&self) {
        let mut covered: HashSet<&str> = HashSet::new();
        for cols in &self.roster.recording.bindings.equipment {
            for col in cols
                .state_telemetry_columns
                .iter()
                .chain(&cols.flow_telemetry_columns)
            {
                covered.insert(col.key.as_ref());
            }
            let named = [
                (cols.defrost_state.is_some(), tk::DEFROST_CYCLE_STATE),
                (cols.er_power.is_some(), tk::BACKUP_ER_KW),
                (cols.shr.is_some(), tk::SHR),
                (cols.fan_power.is_some(), tk::FAN_KW),
                (cols.runtime_fraction.is_some(), tk::RUNTIME_FRACTION),
                (cols.latent_gains.is_some(), tk::LATENT_GAINS_W),
                (cols.duct_losses.is_some(), tk::DUCT_LOSS_W),
            ];
            covered.extend(
                named
                    .into_iter()
                    .filter_map(|(has, key)| has.then_some(key)),
            );
        }
        if self
            .roster
            .recording
            .bindings
            .dwelling
            .scheduled_heating_setpoint
            .is_some()
        {
            // The setpoint-chain telemetry keys are no longer the columns'
            // producer (the typed setpoint state is), but they remain
            // output-scoped telemetry a run at this verbosity surfaces
            // through the chain, so they count as covered.
            covered.insert(tk::SCHEDULE_HEATING_SETPOINT_C);
            covered.insert(tk::SCHEDULE_COOLING_SETPOINT_C);
            covered.insert(tk::RUNTIME_HEATING_SETPOINT_C);
            covered.insert(tk::RUNTIME_COOLING_SETPOINT_C);
        }
        for actor in &self.actors {
            if let Some(tel) = actor.telemetry() {
                covered.extend(tel.keys());
            }
        }
        for &key in tk::OUTPUT_SCOPE_KEYS {
            if !covered.contains(key) {
                tracing::info!(
                    target: "hares::output::coverage",
                    key = key,
                    "output-scoped telemetry key has no output column in the run's reports",
                );
            }
        }
    }
}

/// The declared reporting units of a schema's value columns, in slot order:
/// the row plan converts each producer's SI value once through them.
fn schema_column_units(schema: &Schema) -> Vec<hares_types::Unit> {
    schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| {
            field
                .metadata()
                .get("unit")
                .and_then(|symbol| hares_types::Unit::from_symbol(symbol))
                .unwrap_or(hares_types::Unit::None)
        })
        .collect()
}

/// Appends the catalogue fields a mid-run roster mutation introduced to the
/// frozen union schema, leaving the existing fields' order, types, units and
/// metadata verbatim. The appended fields carry the same unit enrichment a
/// fresh schema build gives them; the union schema's metadata stays the
/// freeze-time catalogue digest. Appended hidden columns follow any
/// freeze-time diagnostics suffix, so `union_schema` must not be re-wrapped
/// in `SchemaSurface`, whose diagnostics offset assumes the block is last.
fn extend_union_schema(
    old_schema: &Schema,
    appended_names: &[String],
    equipment: &[&dyn Equipment],
    catalogue: &Catalogue,
) -> Schema {
    if appended_names.is_empty() {
        return old_schema.clone();
    }
    let extension = enrich_schema_with_telemetry_units(
        build_schema_for_columns(catalogue, appended_names),
        equipment,
        catalogue,
    );
    let mut fields: Vec<_> = old_schema.fields().iter().cloned().collect();
    fields.extend(extension.fields().iter().skip(1).cloned());
    Schema::new_with_metadata(fields, old_schema.metadata().clone())
}
