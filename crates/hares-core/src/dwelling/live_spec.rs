//! Spec-backed live equipment additions and replacements.
//!
//! A live `Dwelling` accepts any typed [`EquipmentSpec`] through one
//! transactional preparation pipeline: spec normalization, DX resolution,
//! live fluid-loop allocation, live-building autosizing, staged schedule
//! injection, dwelling-assigned identity, equipment construction and `init`,
//! port validation, and roster planning. Every fallible step runs before any
//! live state is mutated; on failure the candidate is rejected with its
//! drained warnings and the dwelling is bitwise unchanged. On success the
//! equipment, its resolved entry and setpoint provenance, its post-autosize
//! `HvacStageTable`, its `setpoints_reconciled` entry, its built-in actors
//! and the staged schedule install together.

use std::collections::{BTreeSet, HashMap, HashSet};

use hares_equipment::{
    DetachedEquipment, Equipment, EquipmentRegistry, SetpointReconciliation, StateTransferPolicy,
};
use hares_input::hpxml::equipment::{
    ExplicitEquipmentId, explicit_equipment_id, set_spec_equipment_id,
};
use hares_input::schedule_resolve::{
    LiveScheduleInjectionContext, inject_schedule_into_live_spec, is_water_heater_equipment,
    referenced_schedule_column_indices,
};
use hares_input::{
    DetachedScheduleColumn, EquipmentSpec, HvacStageTable, ScheduleColumnLease,
    ScheduleColumnLeaseGuard, ScheduleInjectionContext, ScheduleTimeSeries, SetpointSource,
    ceiling_fan_months_from_monthly_dry_bulb,
};
use hares_types::rng::RngStream;
use hares_types::{
    EndUse, EquipmentId, HaresError, LoopId, ScheduleColumnRemap, Warning, WaterHeaterScheduleInfo,
    WetApplianceScheduleInfo, ZoneId,
};
use serde_json::{Map, Value};

use crate::resolved::ResolvedEquipment;

use super::conversions;
use super::{Dwelling, Result};

/// Reject a live composite add/replace before any staged mutation.
pub(super) fn live_multi_head_rejection(name: &str) -> HaresError {
    HaresError::Equipment(format!(
        "equipment '{name}': live add/replace of a Multi Head Mini Split is not supported in v1; construct the multi-head system in a DwellingBlueprint so its head zone bindings and simultaneous ideal-capacity solve are resolved at assembly"
    ))
}

/// Materialize a live spec's canonical zone key on the numeric payload that
/// equipment construction and zone-capacitance setup read.
fn bind_live_spec_zone(spec: &mut EquipmentSpec, building: &hares_input::Building) -> Result<()> {
    if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
        return Err(live_multi_head_rejection(spec.effective_instance_name()));
    }
    if !spec.head_zone_keys.is_empty() {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': head_zone_keys is only supported on Multi Head Mini Split equipment",
            spec.effective_instance_name()
        )));
    }
    let Some(zone_key) = spec.zone_key.clone() else {
        return Ok(());
    };
    let zone_index = building.zone_index_by_key(&zone_key).ok_or_else(|| {
        HaresError::Dwelling(format!(
            "equipment '{}' references unknown zone '{}'",
            spec.effective_instance_name(),
            zone_key
        ))
    })?;
    let zone_id = u16::try_from(zone_index + 1).map_err(|_| {
        HaresError::Dwelling(format!("zone '{}' exceeds the u16 zone range", zone_key))
    })?;
    let raw_zone = spec
        .parameters
        .get("zone_id")
        .map(|value| {
            let raw = value.as_f64().filter(|raw| {
                raw.is_finite() && raw.fract() == 0.0 && (1.0..=f64::from(u16::MAX)).contains(raw)
            });
            raw.map(|raw| ZoneId(raw as u16)).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "equipment '{}' has invalid zone_id {}; expected an integer in 1..={}",
                    spec.effective_instance_name(),
                    value,
                    u16::MAX
                ))
            })
        })
        .transpose()?;
    let typed_zone = spec
        .typed_config
        .as_ref()
        .map(hares_equipment::EquipmentConfig::zone_id)
        .transpose()?
        .flatten();
    if let Some(existing) = [raw_zone, typed_zone]
        .into_iter()
        .flatten()
        .find(|existing| existing.0 != zone_id)
    {
        return Err(HaresError::Dwelling(format!(
            "equipment '{}' has conflicting zone bindings: zone_key '{}' resolves to zone {}, but zone_id is {}",
            spec.effective_instance_name(),
            zone_key,
            zone_id,
            existing.0
        )));
    }
    super::blueprint::bind_spec_zone(spec, zone_id, &zone_key)
}

fn wet_appliance_class(name: &str) -> Option<&'static str> {
    ["Clothes Washer", "Dishwasher"]
        .into_iter()
        .find(|class| name == *class)
}

/// Every schedule column referenced by a surviving spec or trait-object
/// equipment, whose derived data must survive the roster change.
fn protected_schedule_column_indices(
    protected_specs: &[&EquipmentSpec],
    protected_equipment: &[&dyn Equipment],
) -> HashSet<usize> {
    protected_specs
        .iter()
        .flat_map(|spec| referenced_schedule_column_indices(spec))
        .chain(
            protected_equipment
                .iter()
                .flat_map(|equipment| equipment.schedule_column_indices()),
        )
        .collect()
}

/// Retires the schedule-managed derived columns exclusively owned by
/// `removed_specs` or their equipment's actual live sources, leaving base
/// columns and columns still referenced by surviving specs or trait-object
/// equipment untouched.
///
/// The retired slots go onto the schedule's free list (or are trimmed when
/// trailing), so a replacement's schedule injection reuses the evictee's
/// column indices instead of appending another generation, while every
/// surviving `ColumnRef` keeps its index.
pub(super) fn retire_live_spec_derived_columns(
    schedule: &mut ScheduleTimeSeries,
    removed_specs: &[&EquipmentSpec],
    removed_schedule_indices: &[usize],
    protected_specs: &[&EquipmentSpec],
    protected_equipment: &[&dyn Equipment],
) {
    if removed_specs.is_empty() && removed_schedule_indices.is_empty() {
        return;
    }
    let protected = protected_schedule_column_indices(protected_specs, protected_equipment);
    let removed: HashSet<usize> = removed_specs
        .iter()
        .flat_map(|spec| referenced_schedule_column_indices(spec))
        .chain(removed_schedule_indices.iter().copied())
        .collect();
    for index in removed {
        if protected.contains(&index) {
            continue;
        }
        schedule.retire_derived_column(index);
    }
}

/// Schedule-derived data carried with returned equipment across remove/re-add
/// and spec replacement. The optional lease guard keeps reserved original
/// indices unavailable while the box exists; `columns` restores the saved
/// values, and `spec` restores the live-spec provenance at its new indices.
pub(super) struct DetachedScheduleAttachment {
    pub(super) spec: EquipmentSpec,
    /// The override root the equipment was originally prepared with. Moving
    /// the box between dwellings must not re-resolve its metadata against
    /// the destination's different overrides.
    pub(super) override_root: Value,
    pub(super) columns: Vec<DetachedScheduleColumn>,
    pub(super) lease_guard: Option<ScheduleColumnLeaseGuard>,
}

/// Source-slot identities retained by a specless equipment box. Unlike a
/// spec-backed box, it has no typed config from which to relocate detached
/// columns, so rejoining requires the same named source at the same index.
pub(super) struct SpeclessScheduleAttachment {
    column_names: Vec<(usize, String)>,
}

impl SpeclessScheduleAttachment {
    pub(super) fn capture(
        equipment: &dyn Equipment,
        schedule: &ScheduleTimeSeries,
    ) -> Result<Option<Self>> {
        let indices = equipment.schedule_column_indices();
        if indices.is_empty() {
            return Ok(None);
        }
        let mut column_names = Vec::with_capacity(indices.len());
        for index in indices {
            let name = schedule.column_names.get(index).cloned().ok_or_else(|| {
                HaresError::Equipment(format!(
                    "equipment '{}' references schedule column {index}, but the schedule has \
                     only {} columns",
                    equipment.descriptor().name,
                    schedule.columns.len()
                ))
            })?;
            column_names.push((index, name));
        }
        Ok(Some(Self { column_names }))
    }

    pub(super) fn validate(
        self,
        equipment: &dyn Equipment,
        schedule: &ScheduleTimeSeries,
        ignored_indices: &[usize],
    ) -> Result<()> {
        let name = equipment.descriptor().name.clone();
        for (index, expected) in self.column_names {
            if ignored_indices.contains(&index) {
                continue;
            }
            let actual = schedule.column_names.get(index);
            let index_matches = actual == Some(&expected);
            let lookup_matches = schedule.column_index.get(&expected) == Some(&index);
            if !index_matches || !lookup_matches {
                return Err(HaresError::Equipment(format!(
                    "equipment '{name}' cannot rejoin with its retained schedule sources: \
                     column {index} held '{expected}' when it left, but the destination slot \
                     holds {:?}; reinitialize the equipment against the destination schedule",
                    actual
                )));
            }
        }
        Ok(())
    }
}

/// Retained schedule state carried by any trait-object roster handoff.
pub(super) enum DetachedRosterAttachment {
    SpecBacked(Box<DetachedScheduleAttachment>),
    Specless(SpeclessScheduleAttachment),
}

/// Schedule-owned state staged for a detached equipment box rejoining through
/// the trait-object entrance. `schedule` is `None` for a spec-only attachment
/// carrying no derived columns.
pub(super) struct StagedDetachedSchedule {
    pub(super) schedule: Option<ScheduleTimeSeries>,
    pub(super) spec: EquipmentSpec,
    pub(super) override_root: Value,
    pub(super) remaps: Vec<ScheduleColumnRemap>,
    pub(super) _lease_guard: Option<ScheduleColumnLeaseGuard>,
}

/// Staged generic-replacement schedule work: the new schedule and the old
/// box's detached state, plus any restored candidate attachment's spec and
/// lease guard held until commit.
pub(super) struct StagedRosterReplace {
    pub(super) schedule: ScheduleTimeSeries,
    pub(super) evicted_attachment: Option<DetachedRosterAttachment>,
    pub(super) candidate_spec: Option<EquipmentSpec>,
    pub(super) candidate_override_root: Option<Value>,
    pub(super) _lease_guard: Option<ScheduleColumnLeaseGuard>,
}

/// The result of restoring a detached attachment into an already-staged
/// schedule.
pub(super) struct RestoredDetachedSchedule {
    pub(super) spec: EquipmentSpec,
    pub(super) override_root: Value,
    pub(super) remaps: Vec<ScheduleColumnRemap>,
    pub(super) lease_guard: Option<ScheduleColumnLeaseGuard>,
}

pub(super) fn is_water_heater_spec(spec: &EquipmentSpec) -> bool {
    is_water_heater_equipment(&spec.name)
}

pub(super) fn is_wet_appliance_spec(spec: &EquipmentSpec) -> bool {
    wet_appliance_class(&spec.name).is_some()
}

pub(super) fn is_wet_appliance_name(name: &str) -> bool {
    wet_appliance_class(name).is_some()
}

fn managed_derived_column_indices(
    schedule: &ScheduleTimeSeries,
    spec: &EquipmentSpec,
) -> Vec<usize> {
    referenced_schedule_column_indices(spec)
        .into_iter()
        .filter(|index| schedule.is_managed_derived_column(*index))
        .collect()
}

/// Detach the derived columns exclusively owned by `spec` or its equipment's
/// actual live sources, and copy columns shared with surviving referrers, so
/// every returned box retains all of its schedule data. The actual sources
/// matter when Preserve installed a donor's source over the candidate spec's
/// shadowed one. With `reserve_slots`, exclusively owned original indices
/// stay reserved until the returned box is dropped or rejoins; without it,
/// those slots are immediately reusable by a replacement candidate and the
/// old box relocates if it later returns. Shared originals stay live for
/// their surviving referrers and need no reservation.
pub(super) fn detach_live_spec_derived_columns_for_handoff(
    schedule: &mut ScheduleTimeSeries,
    spec: EquipmentSpec,
    override_root: Value,
    removed_schedule_indices: &[usize],
    protected_specs: &[&EquipmentSpec],
    protected_equipment: &[&dyn Equipment],
    reserve_slots: bool,
) -> DetachedScheduleAttachment {
    let protected = protected_schedule_column_indices(protected_specs, protected_equipment);
    let indices: Vec<usize> = managed_derived_column_indices(schedule, &spec)
        .into_iter()
        .chain(
            removed_schedule_indices
                .iter()
                .copied()
                .filter(|index| schedule.is_managed_derived_column(*index)),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let exclusive_count = indices
        .iter()
        .filter(|index| !protected.contains(index))
        .count();
    let lease = if reserve_slots && exclusive_count > 0 {
        let lease = ScheduleColumnLease::new();
        let guard = lease.guard();
        Some((lease, guard))
    } else {
        None
    };
    let mut columns = Vec::with_capacity(indices.len());
    for index in indices {
        let detached = if protected.contains(&index) {
            schedule.copy_derived_column(index)
        } else {
            match &lease {
                Some((lease, _)) => schedule.detach_derived_column(index, lease),
                None => schedule.take_derived_column(index),
            }
        };
        if let Some(column) = detached {
            columns.push(column);
        }
    }
    DetachedScheduleAttachment {
        spec,
        override_root,
        columns,
        lease_guard: lease.map(|(_, guard)| guard),
    }
}

/// Wrap a returned equipment box with its detached schedule state, reusing an
/// existing wrapper when the box rejoins and is removed again.
fn attach_schedule_attachment(
    mut equipment: Box<dyn Equipment>,
    attachment: Box<dyn std::any::Any + Send + Sync>,
) -> Box<dyn Equipment> {
    if let Some(wrapper) = equipment.as_detached_equipment_mut() {
        wrapper.set_attachment(attachment);
        equipment
    } else {
        Box::new(DetachedEquipment::new(equipment, attachment))
    }
}

pub(super) fn attach_detached_schedule(
    equipment: Box<dyn Equipment>,
    attachment: DetachedScheduleAttachment,
) -> Box<dyn Equipment> {
    attach_schedule_attachment(equipment, Box::new(attachment))
}

pub(super) fn attach_roster_schedule(
    equipment: Box<dyn Equipment>,
    attachment: DetachedRosterAttachment,
) -> Box<dyn Equipment> {
    match attachment {
        DetachedRosterAttachment::SpecBacked(attachment) => {
            attach_detached_schedule(equipment, *attachment)
        }
        DetachedRosterAttachment::Specless(attachment) => {
            attach_schedule_attachment(equipment, Box::new(attachment))
        }
    }
}

/// Take and downcast the detached schedule attachment from a rejoining
/// equipment box, leaving its behavior untouched if none is present.
pub(super) fn take_detached_roster_attachment(
    equipment: &mut Box<dyn Equipment>,
) -> Result<Option<DetachedRosterAttachment>> {
    let name = equipment.descriptor().name.clone();
    let Some(wrapper) = equipment.as_detached_equipment_mut() else {
        return Ok(None);
    };
    let Some(attachment) = wrapper.take_attachment() else {
        return Ok(None);
    };
    match attachment.downcast::<DetachedScheduleAttachment>() {
        Ok(attachment) => Ok(Some(DetachedRosterAttachment::SpecBacked(attachment))),
        Err(attachment) => match attachment.downcast::<SpeclessScheduleAttachment>() {
            Ok(attachment) => Ok(Some(DetachedRosterAttachment::Specless(*attachment))),
            Err(_) => Err(HaresError::Equipment(format!(
                "equipment '{name}' carries an unrecognized retained roster attachment"
            ))),
        },
    }
}

/// Restore detached derived columns into `schedule` and remap the attached
/// spec's column references. The caller supplies a staged schedule so a
/// failure leaves the live schedule untouched.
pub(super) fn restore_detached_schedule_into(
    schedule: &mut ScheduleTimeSeries,
    attachment: DetachedScheduleAttachment,
) -> Result<RestoredDetachedSchedule> {
    let DetachedScheduleAttachment {
        mut spec,
        override_root,
        columns,
        lease_guard,
    } = attachment;
    let mut remaps = Vec::new();
    for detached in columns {
        let original = detached.col_idx();
        let restored = schedule.restore_detached_column(detached).map_err(|err| {
            HaresError::Equipment(format!(
                "restoring equipment '{}' schedule columns: {err}",
                spec.name
            ))
        })?;
        if original != restored {
            remaps.push(ScheduleColumnRemap {
                from: original,
                to: restored,
            });
        }
    }
    hares_input::remap_schedule_column_indices(&mut spec, &remaps);
    Ok(RestoredDetachedSchedule {
        spec,
        override_root,
        remaps,
        lease_guard,
    })
}

/// Restore detached derived columns into a staged copy of the live schedule
/// and remap the attached spec's column references. Returns the staged
/// schedule only when columns changed; the caller installs it transactionally
/// on success.
pub(super) fn stage_detached_schedule(
    live_schedule: &ScheduleTimeSeries,
    attachment: DetachedScheduleAttachment,
) -> Result<StagedDetachedSchedule> {
    if attachment.columns.is_empty() {
        return Ok(StagedDetachedSchedule {
            schedule: None,
            spec: attachment.spec,
            override_root: attachment.override_root,
            remaps: Vec::new(),
            _lease_guard: attachment.lease_guard,
        });
    }
    let mut staged = live_schedule.clone();
    let restored = restore_detached_schedule_into(&mut staged, attachment)?;
    Ok(StagedDetachedSchedule {
        schedule: Some(staged),
        spec: restored.spec,
        override_root: restored.override_root,
        remaps: restored.remaps,
        _lease_guard: restored.lease_guard,
    })
}

/// One surviving forced-air unit whose shared blower design airflow changes
/// when the candidate joins or replaces its pair member.
pub(super) struct SharedAirflowUpdate {
    pub(super) equipment_index: usize,
    pub(super) design_airflow_m3_s: f64,
}

/// The shared-airflow outcome of a prospective roster change: the in-place
/// updates for surviving forced-air units and, for an incoming spec-backed
/// unit, its resolved design airflow.
#[derive(Default)]
pub(super) struct SharedAirflowPlan {
    pub(super) survivor_updates: Vec<SharedAirflowUpdate>,
    pub(super) incoming_airflow_m3_s: Option<f64>,
}

/// Applies survivor shared-airflow updates to the live equipment vector. The
/// indices address the vector before it is shrunk or replaced.
pub(super) fn apply_shared_airflow_updates(
    equipment: &mut [Box<dyn Equipment>],
    updates: &[SharedAirflowUpdate],
) {
    for update in updates {
        equipment[update.equipment_index]
            .set_shared_design_airflow_m3_s(update.design_airflow_m3_s);
    }
}

/// A surviving forced-air spec/config pair in the prospective airflow
/// resolution, carrying the indices needed to write back the resolved value.
struct AirflowSurvivor {
    config_index: usize,
    equipment_index: usize,
}

/// The fully prepared candidate, ready to commit as one roster change.
struct PreparedLiveSpec {
    equipment: Box<dyn Equipment>,
    /// The candidate's final effective spec (post autosize, schedule
    /// injection, identity assignment, and PV roof attachment). Kept aligned
    /// with the live roster for later roster-wide schedule and blower
    /// reconciliation.
    spec: EquipmentSpec,
    schedule: hares_input::ScheduleTimeSeries,
    /// Existing forced-air units whose shared blower design airflow changes
    /// when this candidate joins/replaces, applied in place at commit while
    /// preserving their dynamic state.
    shared_airflow_updates: Vec<SharedAirflowUpdate>,
    /// The evicted forced-air unit's standalone design airflow, applied to
    /// the returned box at commit so a donor pair's shared value cannot leak
    /// into another dwelling.
    evicted_airflow_m3_s: Option<f64>,
    next_equipment_id: u32,
    stage_table: Option<HvacStageTable>,
    heating_setpoint: Option<SetpointSource>,
    cooling_setpoint: Option<SetpointSource>,
    setpoints_reconciled: Option<Vec<SetpointReconciliation>>,
    /// Detached schedule ownership of the equipment this spec replaces,
    /// attached to the returned box at commit. Spec-backed evictees carry
    /// their detached derived columns; specless evictees retain the named
    /// source identity of every schedule column they reference.
    detached_evicted: Option<DetachedRosterAttachment>,
    warnings: Vec<Warning>,
}

/// Rejects a candidate with the reason and every warning the candidate raised
/// before the failure (staged resolution/schedule warnings plus the
/// equipment's own drained `init` warnings). Mirrors the roster entrances'
/// `RejectedEquipment` contract.
fn reject_live_spec(
    err: HaresError,
    candidate: Option<&mut dyn Equipment>,
    staged: &mut Vec<Warning>,
) -> HaresError {
    if let Some(eq) = candidate {
        eq.drain_warnings(staged);
    }
    HaresError::RejectedEquipment {
        reason: Box::new(err),
        warnings: staged.iter().map(Warning::to_string).collect(),
    }
}

/// Wraps an equipment `init` failure the way assembly does, keeping a typed
/// invalid-parameter error as its own cause and adding operation context to
/// the rest.
fn wrap_init_error(name: &str, err: HaresError) -> HaresError {
    match err {
        err @ HaresError::InvalidEquipmentParameter { .. } => err,
        err => HaresError::Equipment(format!("equipment '{name}' init failed: {err}")),
    }
}

impl Dwelling {
    /// Adds an equipment spec to the live dwelling through the shared
    /// spec-backed preparation pipeline: DX resolution, live-building
    /// autosizing, loop allocation over the live fluid declarations, staged
    /// schedule injection, dwelling-assigned never-reused identity,
    /// `initialize_equipment` with the live electrical service, port
    /// validation, and transactional roster planning.
    ///
    /// The returned equipment is discoverable through
    /// [`Self::equipment`], its resolved parameters and setpoint provenance
    /// through [`Self::resolved_model`], and its post-autosize stage table
    /// through [`Self::hvac_stage_table`].
    ///
    /// # Errors
    ///
    /// [`HaresError::RejectedEquipment`] carrying the candidate's drained
    /// warnings when validation, resolution, autosizing, loop allocation,
    /// schedule injection, RNG-stream allocation, `init`, or roster planning
    /// fails; the dwelling is unchanged in that case.
    pub fn add_equipment_spec(&mut self, spec: EquipmentSpec) -> Result<()> {
        let display_name = spec.effective_instance_name().to_string();
        if self
            .equipment
            .iter()
            .any(|eq| eq.descriptor().name == display_name)
        {
            return Err(HaresError::RejectedEquipment {
                reason: Box::new(HaresError::Equipment(format!(
                    "duplicate equipment name '{display_name}' is not allowed"
                ))),
                warnings: Vec::new(),
            });
        }
        let prepared = self.prepare_live_spec(spec, None, StateTransferPolicy::Fresh)?;
        let planned = self.plan_spec_add(&prepared);
        let (change, plan) = match planned {
            Ok(value) => value,
            Err(err) => {
                let mut prepared = prepared;
                let mut warnings = std::mem::take(&mut prepared.warnings);
                return Err(reject_live_spec(
                    err,
                    Some(prepared.equipment.as_mut()),
                    &mut warnings,
                ));
            }
        };
        self.commit_spec_add(prepared, change, plan);
        Ok(())
    }

    /// Replaces the equipment named `name` with a fresh spec-backed unit
    /// prepared by the same transactional pipeline as
    /// [`Self::add_equipment_spec`], returning the evicted equipment.
    ///
    /// Replacement uses `Fresh` semantics (no state transfer from the
    /// evictee); the replacement receives a never-reused `EquipmentId` and
    /// its resolved entry carries the new spec's setpoint provenance.
    ///
    /// # Errors
    ///
    /// [`HaresError::RejectedEquipment`] with the candidate's drained warnings
    /// when the target does not exist or preparation, validation, `init`, or
    /// roster planning fails; the dwelling is unchanged in that case.
    pub fn replace_equipment_spec(
        &mut self,
        name: &str,
        spec: EquipmentSpec,
    ) -> Result<Box<dyn Equipment>> {
        self.replace_equipment_spec_with_options(name, spec, StateTransferPolicy::Fresh)
    }

    /// Replaces the equipment named `name` with a spec-backed unit under the
    /// given state-transfer policy.
    ///
    /// [`StateTransferPolicy::Fresh`] is exactly
    /// [`Self::replace_equipment_spec`]. [`StateTransferPolicy::Preserve`]
    /// captures the evicted unit's typed continuity state and applies it to
    /// the initialized replacement during preparation, before the schedule,
    /// roster, actor, or resolved-model mutations commit. An unsupported
    /// donor or replacement, or a rejected continuity state, fails closed and
    /// leaves the dwelling bitwise unchanged.
    ///
    /// # Errors
    ///
    /// [`HaresError::RejectedEquipment`] with the candidate's drained warnings
    /// when the target does not exist, preparation, validation, `init`,
    /// continuity transfer, or roster planning fails; the dwelling is
    /// unchanged in that case.
    pub fn replace_equipment_spec_with_options(
        &mut self,
        name: &str,
        spec: EquipmentSpec,
        policy: StateTransferPolicy,
    ) -> Result<Box<dyn Equipment>> {
        let pos = match self
            .equipment
            .iter()
            .position(|eq| eq.descriptor().name == name)
        {
            Some(pos) => pos,
            None => {
                return Err(HaresError::RejectedEquipment {
                    reason: Box::new(HaresError::Dwelling(format!(
                        "equipment '{name}' not found"
                    ))),
                    warnings: Vec::new(),
                });
            }
        };
        let display_name = spec.effective_instance_name().to_string();
        if self
            .equipment
            .iter()
            .enumerate()
            .any(|(i, eq)| i != pos && eq.descriptor().name == display_name)
        {
            return Err(HaresError::RejectedEquipment {
                reason: Box::new(HaresError::Equipment(format!(
                    "duplicate equipment name '{display_name}' is not allowed: it is held by \
                     a surviving equipment; a replacement may reuse only the replaced \
                     equipment's own name"
                ))),
                warnings: Vec::new(),
            });
        }
        let mut prepared = self.prepare_live_spec(spec, Some(name), policy)?;
        if let Err(err) = super::state_transfer::transfer_continuity_state(
            self.equipment[pos].as_ref(),
            prepared.equipment.as_mut(),
            policy,
        ) {
            let mut warnings = std::mem::take(&mut prepared.warnings);
            return Err(reject_live_spec(
                err,
                Some(prepared.equipment.as_mut()),
                &mut warnings,
            ));
        }
        let planned = self.plan_spec_replace(&prepared, pos, name, policy);
        let (change, plan) = match planned {
            Ok(value) => value,
            Err(err) => {
                let mut warnings = std::mem::take(&mut prepared.warnings);
                return Err(reject_live_spec(
                    err,
                    Some(prepared.equipment.as_mut()),
                    &mut warnings,
                ));
            }
        };
        Ok(self.commit_spec_replace(prepared, pos, name, policy, change, plan))
    }

    pub(super) fn local_override_root(&self) -> Value {
        self.blueprint
            .settings
            .overrides
            .clone()
            .unwrap_or_else(|| Value::Object(Map::new()))
    }

    pub(super) fn live_override_root_for(&self, name: &str) -> Value {
        self.live_equipment_override_roots
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.local_override_root())
    }

    fn live_fluid_loops(&self) -> HashSet<LoopId> {
        let mut loops: HashSet<LoopId> = self.fluid_solver.loop_types().keys().copied().collect();
        for eq in &self.equipment {
            for decl in eq.ports() {
                if let Some(loop_id) = decl.loop_id {
                    loops.insert(loop_id);
                }
            }
        }
        loops
    }

    fn live_boiler_loops(&self, replace_name: Option<&str>) -> HashSet<LoopId> {
        self.equipment
            .iter()
            .filter(|eq| {
                replace_name.is_none_or(|name| eq.descriptor().name != name)
                    && matches!(
                        eq.descriptor().equipment_type.as_ref(),
                        "Gas Boiler" | "Electric Boiler"
                    )
            })
            .flat_map(|eq| eq.ports())
            .filter_map(|decl| decl.loop_id)
            .collect()
    }

    fn live_pre_period_columns(&self) -> Result<Option<Vec<hares_input::ScheduleColumn>>> {
        let bp = &self.blueprint;
        let mut pre_period_schedule = (*bp.resampled_schedule).clone();
        hares_input::apply_unavailable_periods(
            &mut pre_period_schedule,
            &bp.building.unavailable_periods,
        )
    }

    fn live_wet_appliance_specs(&self, replace_name: Option<&str>) -> Vec<EquipmentSpec> {
        self.live_wet_appliance_specs_excluding(|name| {
            replace_name.is_some_and(|target| target == name)
        })
    }

    fn wet_appliance_spec_from_info(
        equipment: &dyn Equipment,
        class: &str,
        info: WetApplianceScheduleInfo,
    ) -> EquipmentSpec {
        let desc = equipment.descriptor();
        let mut parameters = Map::new();
        parameters.insert(
            "daily_hot_water_m3".to_string(),
            Value::from(info.daily_hot_water_m3),
        );
        parameters.insert(
            "is_shared_appliance".to_string(),
            Value::from(info.is_shared_appliance),
        );
        parameters.insert(
            "attached_hot_water_distribution".to_string(),
            Value::from(info.attached_hot_water_distribution),
        );
        if let Some(id) = info.attached_water_heating_system_id {
            parameters.insert(
                "attached_water_heating_system_id".to_string(),
                Value::from(id),
            );
        }
        EquipmentSpec {
            distribution_system_idref: None,
            name: class.to_string(),
            instance_name: Some(desc.name.clone()),
            fuel_type: desc.fuel,
            parameters,
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn wet_appliance_spec_for(&self, equipment: &dyn Equipment) -> Option<EquipmentSpec> {
        let desc = equipment.descriptor();
        let class = wet_appliance_class(desc.equipment_type.as_ref())
            .or_else(|| wet_appliance_class(&desc.name))?;
        if let Some(spec) = self
            .live_equipment_specs
            .get(&desc.name)
            .filter(|spec| spec.name == class)
        {
            return Some(spec.clone());
        }
        self.specless_wet_appliance_spec_for(equipment)
    }

    /// Resolves a wet appliance's authoritative spec from the equipment's own
    /// schedule metadata, falling back to the blueprint spec when absent.
    /// Never consults `live_equipment_specs`: an incoming specless candidate
    /// reusing an evicted target's name must resolve its own metadata rather
    /// than the target's retained spec.
    fn specless_wet_appliance_spec_for(&self, equipment: &dyn Equipment) -> Option<EquipmentSpec> {
        let desc = equipment.descriptor();
        let class = wet_appliance_class(desc.equipment_type.as_ref())
            .or_else(|| wet_appliance_class(&desc.name))?;
        if let Some(info) = equipment.wet_appliance_schedule_info() {
            return Some(Self::wet_appliance_spec_from_info(equipment, class, info));
        }
        self.blueprint
            .equipment_specs
            .iter()
            .find(|spec| spec.name == class)
            .cloned()
    }

    fn live_wet_appliance_specs_excluding(
        &self,
        excluded: impl Fn(&str) -> bool,
    ) -> Vec<EquipmentSpec> {
        self.equipment
            .iter()
            .filter(|eq| !excluded(&eq.descriptor().name))
            .filter_map(|eq| self.wet_appliance_spec_for(eq.as_ref()))
            .collect()
    }

    fn equipment_water_heater_schedule_info(
        equipment: &dyn Equipment,
    ) -> Option<WaterHeaterScheduleInfo> {
        if equipment.descriptor().end_use != EndUse::WATER_HEATING {
            return None;
        }
        let info = equipment.water_heater_schedule_info()?;
        info.appliance_draw_column_index?;
        Some(info)
    }

    fn survivor_water_heater_schedule_info(
        &self,
        equipment: &dyn Equipment,
    ) -> Option<WaterHeaterScheduleInfo> {
        let desc = equipment.descriptor();
        if desc.end_use != EndUse::WATER_HEATING {
            return None;
        }
        if let Some(spec) = self
            .live_equipment_specs
            .get(&desc.name)
            .filter(|spec| is_water_heater_equipment(&spec.name))
        {
            return Some(hares_input::water_heater_schedule_info(spec));
        }
        Self::equipment_water_heater_schedule_info(equipment)
    }

    fn live_water_heater_schedules(
        &self,
        replace_name: Option<&str>,
    ) -> Vec<WaterHeaterScheduleInfo> {
        self.live_water_heater_schedules_excluding(|name| {
            replace_name.is_some_and(|target| target == name)
        })
    }

    fn live_water_heater_schedules_excluding(
        &self,
        excluded: impl Fn(&str) -> bool,
    ) -> Vec<WaterHeaterScheduleInfo> {
        self.equipment
            .iter()
            .filter(|eq| !excluded(&eq.descriptor().name))
            .filter_map(|eq| self.survivor_water_heater_schedule_info(eq.as_ref()))
            .collect()
    }

    /// Builds the equipment-owned forced-air candidate for an initialized
    /// unit without a retained spec, failing closed when the metadata a
    /// forced-air class owes is unavailable.
    fn shared_airflow_candidate_for_equipment(
        &self,
        equipment: &dyn Equipment,
    ) -> Result<Option<super::design_airflow::AirflowCandidate>> {
        let desc = equipment.descriptor();
        if !super::design_airflow::uses_shared_airflow_resolution(desc.equipment_type.as_ref()) {
            return Ok(None);
        }
        let info = equipment.shared_airflow_info().ok_or_else(|| {
            HaresError::Equipment(format!(
                "forced-air equipment '{}' ({}) has no shared-airflow metadata; cannot \
                 reconcile shared blower design airflow across the live roster",
                desc.name, desc.equipment_type
            ))
        })?;
        let candidate = super::design_airflow::candidate_for_equipment(equipment, &info)
            .ok_or_else(|| {
                HaresError::Equipment(format!(
                    "forced-air equipment '{}' ({}) has no resolvable shared-airflow metadata; \
                     cannot reconcile shared blower design airflow across the live roster",
                    desc.name, desc.equipment_type
                ))
            })?;
        Ok(Some(candidate))
    }

    /// The standalone design airflow for an evicted box: spec-backed units
    /// use their retained spec and donor override root, specless units their
    /// equipment-owned metadata.
    pub(super) fn evicted_standalone_airflow_m3_s(
        &self,
        equipment: &dyn Equipment,
    ) -> Result<Option<f64>> {
        let name = equipment.descriptor().name.clone();
        if let Some(spec) = self.live_equipment_specs.get(&name) {
            return self.standalone_shared_airflow_m3_s(spec, &self.live_override_root_for(&name));
        }
        Ok(self
            .shared_airflow_candidate_for_equipment(equipment)?
            .and_then(|candidate| super::design_airflow::standalone_candidate_airflow(&candidate)))
    }

    /// Resolves shared blower design airflow across the prospective roster
    /// (surviving forced-air units plus the candidate), writes a paired or
    /// reverted value onto `candidate_cfg`, and returns the in-place updates
    /// for surviving equipment whose value changes plus the candidate's own
    /// resolved airflow. The candidate is only constructed after this
    /// resolution, matching assembly's ordering.
    fn resolve_live_shared_airflow(
        &self,
        candidate_spec: &EquipmentSpec,
        candidate_cfg: &mut hares_equipment::EquipmentConfig,
        candidate_stage_table: Option<&HvacStageTable>,
        replace_name: Option<&str>,
    ) -> Result<SharedAirflowPlan> {
        let candidate = super::design_airflow::uses_shared_airflow_resolution(&candidate_spec.name)
            .then(|| {
                super::design_airflow::candidate_for_spec(
                    candidate_spec,
                    candidate_cfg,
                    candidate_stage_table,
                )
            });
        self.resolve_shared_airflow_across_roster(
            |name| replace_name.is_some_and(|target| target == name),
            candidate,
            Some(candidate_cfg),
        )
    }

    /// Plans shared blower design airflow across the surviving forced-air
    /// units (excluding `excluded`) plus an optional incoming spec backed by
    /// `override_root` or an initialized specless equipment candidate, without
    /// mutating live equipment. The incoming cfg is resolved from its own
    /// retained spec and override root, so a returned box keeps its donor
    /// provenance.
    pub(super) fn plan_roster_shared_airflow(
        &self,
        excluded: impl Fn(&str) -> bool,
        incoming: Option<(&EquipmentSpec, &Value)>,
        incoming_equipment: Option<&dyn Equipment>,
    ) -> Result<SharedAirflowPlan> {
        let candidate = match incoming {
            Some((spec, override_root)) => {
                if !super::design_airflow::uses_shared_airflow_resolution(&spec.name) {
                    None
                } else {
                    let cfg = conversions::merged_equipment_config(spec, override_root)?;
                    let stage_table = HvacStageTable::from_spec_and_effective_config(
                        spec,
                        &cfg,
                        hares_input::declares_autosize(spec),
                    )?;
                    Some(super::design_airflow::candidate_for_spec(
                        spec,
                        &cfg,
                        stage_table.as_ref(),
                    ))
                }
            }
            None => match incoming_equipment {
                Some(eq) => self.shared_airflow_candidate_for_equipment(eq)?,
                None => None,
            },
        };
        self.resolve_shared_airflow_across_roster(excluded, candidate, None)
    }

    /// The standalone design airflow of a spec-backed forced-air unit: its
    /// explicit `design_airflow_m3_s` when set, otherwise its own maximum.
    pub(super) fn standalone_shared_airflow_m3_s(
        &self,
        spec: &EquipmentSpec,
        override_root: &Value,
    ) -> Result<Option<f64>> {
        if !super::design_airflow::uses_shared_airflow_resolution(&spec.name) {
            return Ok(None);
        }
        let cfg = conversions::merged_equipment_config(spec, override_root)?;
        let stage_table = HvacStageTable::from_spec_and_effective_config(
            spec,
            &cfg,
            hares_input::declares_autosize(spec),
        )?;
        let specs = [spec.clone()];
        let mut configs = [super::design_airflow::PreparedAirflowConfig {
            spec_index: 0,
            config: cfg,
            stage_table,
        }];
        Ok(super::design_airflow::resolve_live_shared_design_airflow(&specs, &mut configs)[0])
    }

    fn resolve_shared_airflow_across_roster(
        &self,
        excluded: impl Fn(&str) -> bool,
        incoming_candidate: Option<super::design_airflow::AirflowCandidate>,
        incoming_cfg: Option<&mut hares_equipment::EquipmentConfig>,
    ) -> Result<SharedAirflowPlan> {
        let mut candidates = Vec::new();
        let mut survivors: Vec<AirflowSurvivor> = Vec::new();
        for (eq_idx, eq) in self.equipment.iter().enumerate() {
            let desc = eq.descriptor();
            if excluded(&desc.name) {
                continue;
            }
            let candidate = if let Some(existing_spec) = self.live_equipment_specs.get(&desc.name) {
                if !super::design_airflow::uses_shared_airflow_resolution(&existing_spec.name) {
                    continue;
                }
                let cfg = conversions::merged_equipment_config(
                    existing_spec,
                    &self.live_override_root_for(&desc.name),
                )?;
                let stage_table = HvacStageTable::from_spec_and_effective_config(
                    existing_spec,
                    &cfg,
                    hares_input::declares_autosize(existing_spec),
                )?;
                super::design_airflow::candidate_for_spec(existing_spec, &cfg, stage_table.as_ref())
            } else {
                match self.shared_airflow_candidate_for_equipment(eq.as_ref())? {
                    Some(candidate) => candidate,
                    None => continue,
                }
            };
            let config_index = candidates.len();
            candidates.push(candidate);
            survivors.push(AirflowSurvivor {
                config_index,
                equipment_index: eq_idx,
            });
        }
        let candidate_index = incoming_candidate.map(|candidate| {
            let index = candidates.len();
            candidates.push(candidate);
            index
        });
        if candidates.is_empty() {
            return Ok(SharedAirflowPlan::default());
        }
        let resolution = super::design_airflow::resolve_candidates(&candidates);
        if let (Some(index), Some(cfg)) = (candidate_index, incoming_cfg) {
            super::design_airflow::apply_derived_candidate_airflow(
                cfg,
                &candidates,
                &resolution,
                index,
            );
        }
        let incoming_airflow_m3_s =
            candidate_index.and_then(|index| resolution.effective().get(index).copied().flatten());
        let mut survivor_updates = Vec::new();
        for survivor in survivors {
            let Some(design_airflow_m3_s) = resolution
                .effective()
                .get(survivor.config_index)
                .copied()
                .flatten()
            else {
                continue;
            };
            let current = self.equipment[survivor.equipment_index].shared_design_airflow_m3_s();
            if current.is_some_and(|current| current.to_bits() != design_airflow_m3_s.to_bits()) {
                survivor_updates.push(SharedAirflowUpdate {
                    equipment_index: survivor.equipment_index,
                    design_airflow_m3_s,
                });
            }
        }
        Ok(SharedAirflowPlan {
            survivor_updates,
            incoming_airflow_m3_s,
        })
    }

    fn zone_capacitances_j_per_k(&self) -> Result<HashMap<ZoneId, f64>> {
        let bp = &self.blueprint;
        let inputs: Vec<hares_envelope::ZoneInput> = self
            .resolved
            .zones
            .iter()
            .map(|zone| hares_envelope::ZoneInput {
                floor_area_m2: zone.floor_area_m2,
                volume_m3: Some(zone.volume_m3),
                temperature_capacitance_multiplier: bp.building.temperature_capacitance_multiplier,
            })
            .collect();
        let pressure =
            hares_physics::air_properties::standard_pressure_pa(bp.site_location.elevation_m);
        let capacitances = hares_envelope::derive_zone_capacitances(&inputs, pressure)
            .map_err(|err| HaresError::Envelope(err.to_string()))?;
        Ok(self
            .resolved
            .zones
            .iter()
            .map(|zone| zone.id)
            .zip(capacitances)
            .collect())
    }

    /// Assigns the candidate's dwelling equipment identity through its config
    /// channel: an absent id receives the next never-reused id; an explicit
    /// non-zero id is collision-checked against the entire live roster
    /// (including a replace target), rejected below the never-reused
    /// high-water mark, and rejected at `u32::MAX` where the counter cannot
    /// advance; an explicit zero or malformed id is left for the
    /// post-construction unassigned-id diagnosis.
    fn assign_live_spec_identity(&self, spec: &mut EquipmentSpec) -> Result<u32> {
        let name = spec.effective_instance_name().to_string();
        match explicit_equipment_id(spec) {
            ExplicitEquipmentId::Absent => {
                let mut candidate = self.next_equipment_id;
                while self
                    .equipment
                    .iter()
                    .any(|eq| eq.descriptor().id.0 == candidate)
                {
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
                set_spec_equipment_id(spec, candidate);
                Ok(self.next_equipment_id.max(candidate + 1))
            }
            ExplicitEquipmentId::Malformed(_) | ExplicitEquipmentId::Valid(0) => {
                Ok(self.next_equipment_id)
            }
            ExplicitEquipmentId::Valid(id) => {
                if let Some(existing) = self.equipment.iter().find(|eq| eq.descriptor().id.0 == id)
                {
                    return Err(HaresError::Equipment(format!(
                        "duplicate equipment id {:?}: equipment '{name}' cannot join \
                         a dwelling that already has '{}' on that id; ids are \
                         dwelling-assigned; omit the explicit id and the dwelling \
                         will assign one",
                        EquipmentId(id),
                        existing.descriptor().name
                    )));
                }
                if id < self.next_equipment_id {
                    return Err(HaresError::Equipment(format!(
                        "equipment id {:?}: equipment '{name}' cannot reuse an id below the \
                         dwelling's next never-reused id {}; ids are dwelling-assigned; omit \
                         the explicit id and the dwelling will assign one",
                        EquipmentId(id),
                        self.next_equipment_id
                    )));
                }
                if id == u32::MAX {
                    return Err(HaresError::Equipment(format!(
                        "equipment id {:?}: equipment '{name}' cannot advance the dwelling's \
                         never-reused id counter past u32::MAX; accepting and later removing \
                         this id would let a subsequent automatic assignment reuse it",
                        EquipmentId(id)
                    )));
                }
                set_spec_equipment_id(spec, id);
                Ok(self.next_equipment_id.max(id + 1))
            }
        }
    }

    pub(super) fn restored_spec_stage_table(
        &self,
        spec: &EquipmentSpec,
        override_root: &Value,
    ) -> Result<Option<HvacStageTable>> {
        let autosize = hares_input::declares_autosize(spec);
        if HvacStageTable::from_spec_with_autosize(spec, autosize)?.is_none() {
            return Ok(None);
        }
        let cfg = conversions::merged_equipment_config(spec, override_root)?;
        HvacStageTable::from_spec_and_effective_config(spec, &cfg, autosize)
    }

    pub(super) fn restored_spec_setpoints_reconciled(
        &self,
        spec: &EquipmentSpec,
    ) -> Result<Option<Vec<SetpointReconciliation>>> {
        Ok(spec
            .typed_config
            .as_ref()
            .and_then(|config| config.setpoints_reconciled.clone()))
    }

    pub(super) fn resolved_spec_setpoints(
        &self,
        spec: &EquipmentSpec,
        override_root: &Value,
    ) -> Result<(Option<SetpointSource>, Option<SetpointSource>)> {
        let empty = Map::new();
        let root = override_root.as_object().unwrap_or(&empty);
        let layers = hares_input::hpxml::override_layers_for_spec(root, spec)?;
        let heating = match conversions::override_constant_setpoint_value(layers, "heating") {
            Some(setpoint_c) => Some(SetpointSource::OverrideConstant { setpoint_c }),
            None => spec.heating_setpoint_source.clone(),
        };
        let cooling = match conversions::override_constant_setpoint_value(layers, "cooling") {
            Some(setpoint_c) => Some(SetpointSource::OverrideConstant { setpoint_c }),
            None => spec.cooling_setpoint_source.clone(),
        };
        Ok((heating, cooling))
    }

    /// The shared preparation pipeline: everything fallible before the live
    /// roster is touched. `replace_name` carries the target equipment's name
    /// on the replacement path so boiler-loop coupling, water-heater
    /// apportionment, and shared blower design airflow are resolved against
    /// the surviving roster rather than the equipment being evicted. `policy`
    /// also protects an HVAC donor's live setpoint columns under `Preserve`.
    fn prepare_live_spec(
        &self,
        mut spec: EquipmentSpec,
        replace_name: Option<&str>,
        policy: StateTransferPolicy,
    ) -> Result<PreparedLiveSpec> {
        let bp = &self.blueprint;
        let defaults = bp.inputs.defaults.store();
        let override_root = self.local_override_root();
        let mut staged_warnings: Vec<Warning> = Vec::new();

        let is_multi_head = hares_input::hpxml::is_multi_head_mini_split(&spec.name);
        if !is_multi_head && !spec.head_zone_keys.is_empty() {
            return Err(HaresError::Equipment(format!(
                "equipment '{}': head_zone_keys is only supported on Multi Head Mini Split equipment",
                spec.effective_instance_name()
            )));
        }
        if is_multi_head {
            if spec.zone_key.is_some() || spec.parameters.contains_key("zone_id") {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id",
                    spec.effective_instance_name()
                )));
            }
            if spec.head_zone_keys.len() < 2 {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}': head_zone_keys must contain at least 2 heads mapped to unique conditioned indoor zones",
                    spec.effective_instance_name()
                )));
            }
            return Err(live_multi_head_rejection(spec.effective_instance_name()));
        }
        if let Some(target) = replace_name {
            let target_is_composite =
                self.live_equipment_specs
                    .get(target)
                    .is_some_and(|existing| {
                        hares_input::hpxml::is_multi_head_mini_split(&existing.name)
                    })
                    || self.equipment.iter().any(|equipment| {
                        let descriptor = equipment.descriptor();
                        descriptor.name == target
                            && descriptor.equipment_type.as_ref() == "Multi Head Mini Split"
                    });
            if target_is_composite {
                return Err(live_multi_head_rejection(target));
            }
        }

        conversions::apply_spec_bag_to_typed_config(&mut spec)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        bind_live_spec_zone(&mut spec, &bp.building)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        if spec.zip_params.is_none()
            && spec
                .typed_config
                .as_ref()
                .is_none_or(|typed| typed.zip.is_none())
        {
            spec.zip_params = defaults.zip_params(&spec.name).cloned();
        }
        hares_input::resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut staged_warnings)
            .map_err(|err| {
                reject_live_spec(
                    HaresError::Equipment(err.to_string()),
                    None,
                    &mut staged_warnings,
                )
            })?;
        let autosize_deferred = hares_input::declares_autosize(&spec);

        let live_loops = self.live_fluid_loops();
        let live_boiler_loops = self.live_boiler_loops(replace_name);
        super::loop_allocator::allocate_loop_ids_live(&mut spec, &live_loops, &live_boiler_loops)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        let duct_params = hares_input::hpxml::resolve_hvac::compute_duct_dse_params(
            &bp.building,
            Some(&bp.site_location),
        )
        .map_err(|err| {
            reject_live_spec(
                HaresError::Dwelling(format!("autosizing: duct DSE parameters: {err}")),
                None,
                &mut staged_warnings,
            )
        })?;
        let autosize_ctx = super::autosize::AutosizeContext {
            design_conditions: bp.design_conditions,
            weather_lat: bp.site_location.latitude_deg,
            weather_lon: bp.site_location.longitude_deg,
            weather_elevation_m: bp.site_location.elevation_m,
            duct_params,
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let state_reset_thermal = if super::autosize::needs_hvac_autosize(&spec) {
            Some(
                self.thermal_solver
                    .clone_with_state(&self.initial_thermal_state)
                    .map_err(|err| {
                        reject_live_spec(
                            HaresError::Envelope(format!(
                                "live HVAC autosizing state reference: {err}"
                            )),
                            None,
                            &mut staged_warnings,
                        )
                    })?,
            )
        } else {
            None
        };
        let thermal_for_autosize = state_reset_thermal.as_ref().unwrap_or(&self.thermal_solver);
        // The simultaneous design-day solve needs every zone-bound HVAC
        // spec, including explicitly sized survivors whose control profiles
        // determine their zones' design targets. Only the incoming spec is
        // autosized: surviving specs already had their autosize flags
        // consumed during assembly. Keep roster order and exclude the
        // replacement target, matching a fresh blueprint composition.
        let mut autosize_specs = if super::autosize::needs_hvac_autosize(&spec) {
            self.equipment
                .iter()
                .filter(|equipment| {
                    replace_name.is_none_or(|target| target != equipment.descriptor().name)
                })
                .filter_map(|equipment| {
                    self.live_equipment_specs
                        .get(&equipment.descriptor().name)
                        .cloned()
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        autosize_specs.push(spec);
        super::autosize::autosize_equipment_capacities(
            &mut autosize_specs,
            thermal_for_autosize,
            &autosize_ctx,
            &bp.building,
            &override_root,
        )
        .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        spec = autosize_specs
            .pop()
            .expect("the incoming equipment spec is appended before autosizing");

        let n_bedrooms =
            hares_input::hpxml::extract_bedroom_count(&bp.building, bp.settings.patches.as_ref())
                .map_err(|err| {
                reject_live_spec(
                    HaresError::Dwelling(format!("water heater autosizing: {err}")),
                    None,
                    &mut staged_warnings,
                )
            })?;
        super::autosize::autosize_water_heater_capacities(
            std::slice::from_mut(&mut spec),
            Some(n_bedrooms),
            self.initial_mains_temp_c,
        )
        .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        let mut staged_schedule = self.environment.schedule().clone();
        let mut detached_evicted = None;
        if let Some(target_name) = replace_name {
            let evicted_schedule_indices = self
                .equipment
                .iter()
                .find(|equipment| equipment.descriptor().name == target_name)
                .map(|equipment| equipment.schedule_column_indices())
                .unwrap_or_default();
            if let Some(evicted_spec) = self.live_equipment_specs.get(target_name) {
                let mut protected: Vec<&EquipmentSpec> = self
                    .live_equipment_specs
                    .iter()
                    .filter(|(name, _)| name.as_str() != target_name)
                    .map(|(_, surviving)| surviving)
                    .collect();
                // A candidate that explicitly reuses one of the evicted unit's
                // derived columns keeps that column alive for its own injection.
                protected.push(&spec);
                // HVAC Preserve copies the donor's live sources after schedule
                // injection. Protect those actual references, not just the
                // retained spec's, so their derived columns stay active for
                // the replacement while the evicted box receives copies.
                let preserve_hvac_sources = policy == StateTransferPolicy::Preserve
                    && self
                        .equipment
                        .iter()
                        .find(|equipment| equipment.descriptor().name == target_name)
                        .is_some_and(|equipment| equipment.thermostat_axes().is_some());
                let surviving_equipment: Vec<&dyn Equipment> = self
                    .equipment
                    .iter()
                    .filter(|equipment| {
                        preserve_hvac_sources || equipment.descriptor().name != target_name
                    })
                    .map(AsRef::as_ref)
                    .collect();
                detached_evicted = Some(DetachedRosterAttachment::SpecBacked(Box::new(
                    detach_live_spec_derived_columns_for_handoff(
                        &mut staged_schedule,
                        evicted_spec.clone(),
                        self.live_override_root_for(target_name),
                        &evicted_schedule_indices,
                        &protected,
                        &surviving_equipment,
                        false,
                    ),
                )));
            } else if let Some(evicted) = self
                .equipment
                .iter()
                .find(|equipment| equipment.descriptor().name == target_name)
            {
                detached_evicted = SpeclessScheduleAttachment::capture(
                    evicted.as_ref(),
                    self.environment.schedule(),
                )
                .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?
                .map(DetachedRosterAttachment::Specless);
            }
        }
        // The pre-period columns are the assembly-time pre-zeroing shape; the
        // live environment schedule already carries the zeroed columns.
        let pre_period_columns = self
            .live_pre_period_columns()
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        let schedule_upsample_factor = self.environment.schedule_upsample_factor();
        let needs_ceiling_fan_climate =
            spec.name == "Ceiling Fan" && !spec.parameters.contains_key("max_electric_power_w");
        let ceiling_fan_months = needs_ceiling_fan_climate
            .then(|| {
                bp.inputs
                    .weather
                    .monthly_avg_dry_bulb_c()
                    .map(|monthly_c| ceiling_fan_months_from_monthly_dry_bulb(&monthly_c))
            })
            .flatten();
        let candidate_is_water_heater = is_water_heater_equipment(&spec.name);
        let replaced_water_heaters = replace_name
            .and_then(|name| {
                self.equipment
                    .iter()
                    .find(|eq| eq.descriptor().name == name)
            })
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .map_or(0, |_| 1);
        let previous_water_heaters = self
            .equipment
            .iter()
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .count();
        let live_water_heaters = previous_water_heaters - replaced_water_heaters
            + usize::from(candidate_is_water_heater);
        let replaced_is_wet_appliance = replace_name
            .and_then(|name| {
                self.equipment
                    .iter()
                    .find(|eq| eq.descriptor().name == name)
            })
            .is_some_and(|eq| {
                let desc = eq.descriptor();
                wet_appliance_class(desc.equipment_type.as_ref()).is_some()
                    || wet_appliance_class(&desc.name).is_some()
            });
        let candidate_is_wet_appliance = wet_appliance_class(&spec.name).is_some();
        let mut wet_appliance_specs = self.live_wet_appliance_specs(replace_name);
        if candidate_is_wet_appliance {
            wet_appliance_specs.push(spec.clone());
        }
        let surviving_water_heater_specs = self.live_water_heater_schedules(replace_name);
        let profiles = bp.inputs.defaults.profiles();
        inject_schedule_into_live_spec(
            &mut spec,
            &mut staged_schedule,
            pre_period_columns.as_deref(),
            schedule_upsample_factor,
            Some(profiles.as_ref()),
            ScheduleInjectionContext { ceiling_fan_months },
            LiveScheduleInjectionContext {
                wet_appliance_specs: &wet_appliance_specs,
                water_heater_count: live_water_heaters,
                previous_water_heater_count: previous_water_heaters,
                wet_appliance_changed: replaced_is_wet_appliance || candidate_is_wet_appliance,
                water_heater_slot: self.equipment.len(),
                surviving_water_heater_specs: &surviving_water_heater_specs,
            },
            &mut staged_warnings,
        )
        .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        let planned_next_equipment_id = self
            .assign_live_spec_identity(&mut spec)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        // Run the same roof-attachment pass assembly applies to a PV-owning
        // candidate, reserving the live resident arrays' collector area
        // first, so a live addition without an explicit attachment lands on
        // the same roof the blueprint assembly would choose.
        let mut pv_warnings = super::WarningLog::new();
        super::attach_pv_to_roofs(
            std::slice::from_mut(&mut spec),
            &bp.building,
            self.environment.surface_geometry(),
            &mut pv_warnings,
            &override_root,
            &self
                .equipment
                .iter()
                .filter(|eq| replace_name.is_none_or(|name| eq.descriptor().name != name))
                .flat_map(|eq| eq.pv_roof_attachments())
                .collect::<Vec<_>>(),
        )
        .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        staged_warnings.extend(pv_warnings.take());

        let mut merged_cfg = conversions::merged_equipment_config(&spec, &override_root)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        let stage_table =
            HvacStageTable::from_spec_and_effective_config(&spec, &merged_cfg, autosize_deferred)
                .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        let shared_airflow = self
            .resolve_live_shared_airflow(&spec, &mut merged_cfg, stage_table.as_ref(), replace_name)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        let evicted_airflow_m3_s = match replace_name {
            Some(name) => match self
                .equipment
                .iter()
                .find(|eq| eq.descriptor().name == name)
            {
                Some(evicted) => self
                    .evicted_standalone_airflow_m3_s(evicted.as_ref())
                    .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?,
                None => None,
            },
            None => None,
        };
        let setpoints_reconciled = merged_cfg.setpoints_reconciled.clone();
        for warning in conversions::cross_tier_setpoint_warnings(&merged_cfg.name, &merged_cfg) {
            staged_warnings.push(warning);
        }
        conversions::validate_battery_controls(
            std::slice::from_ref(&spec),
            &override_root,
            &bp.inputs.hpxml.record().display(),
        )
        .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        let zone_capacitances = self
            .zone_capacitances_j_per_k()
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        let zone_map = super::zone_role_map(&bp.building)
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;

        merged_cfg.bldg_id = self.bldg_id;
        let registry = EquipmentRegistry::new();
        let mut eq = super::create_equipment_from_config(&registry, merged_cfg.clone())
            .map_err(|err| reject_live_spec(err, None, &mut staged_warnings))?;
        if eq.descriptor().id.0 == 0 {
            let err = super::unassigned_equipment_id_rejection(&spec, &eq.descriptor().name);
            return Err(reject_live_spec(
                err,
                Some(eq.as_mut()),
                &mut staged_warnings,
            ));
        }
        merged_cfg.zone_map = Some(zone_map.clone());
        if eq.uses_rng_stream() {
            let identity = super::rng_identity(&spec);
            if identity.starts_with(hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX)
                || identity == hares_types::rng::SCENARIO_SAMPLER_IDENTITY
            {
                let err = HaresError::Dwelling(format!(
                    "event load '{}' (identity '{identity}') carries a reserved stream \
                     identity: the '{}'-prefixed and the '{}' identities are the \
                     schedule diversity's and the scenario sampler's alone; give the \
                     equipment a different HPXML SystemIdentifier id or instance name",
                    merged_cfg.name,
                    hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX,
                    hares_types::rng::SCENARIO_SAMPLER_IDENTITY,
                ));
                return Err(reject_live_spec(
                    err,
                    Some(eq.as_mut()),
                    &mut staged_warnings,
                ));
            }
            let stream = RngStream::event_load(self.rng.get_seed(), &identity);
            if let Some(other) = self.equipment.iter().find(|other| {
                replace_name.is_none_or(|replaced| other.descriptor().name.as_str() != replaced)
                    && other.rng_stream_state().is_some_and(|state| {
                        state.seed == stream.seed && state.stream == stream.stream
                    })
            }) {
                let err = HaresError::Dwelling(format!(
                    "equipment '{}' and equipment '{}' map to the same random stream; \
                     give each a unique random-stream identity",
                    merged_cfg.name,
                    other.descriptor().name
                ));
                return Err(reject_live_spec(
                    err,
                    Some(eq.as_mut()),
                    &mut staged_warnings,
                ));
            }
            merged_cfg.rng_stream = Some(stream);
        }
        let zone_capacitance = super::equipment_zone_capacitance_j_per_k(
            &merged_cfg,
            &eq.descriptor().end_use,
            &zone_map,
            &zone_capacitances,
        )
        .map_err(|err| reject_live_spec(err, Some(eq.as_mut()), &mut staged_warnings))?;
        if let Some(cap) = zone_capacitance {
            merged_cfg.zone_capacitance_j_per_k = cap;
        }
        // A PV-owning candidate (standalone PV or a hybrid battery's DC array)
        // validates its irradiance surface against the environment state it
        // initializes from. Stage the new orientation(s) onto a cloned
        // environment manager and evaluate them for the live step, leaving the
        // dwelling's environment untouched until the roster change commits.
        let mut staged_pv_environment = None;
        if let Some(owner) = super::resolve_pv_owner(&spec, &override_root)
            .map_err(|err| reject_live_spec(err, Some(eq.as_mut()), &mut staged_warnings))?
        {
            let display = spec.effective_instance_name();
            let orientations = owner
                .harvest_spec()
                .irradiance_orientations(display)
                .map_err(|err| {
                    reject_live_spec(
                        HaresError::Dwelling(format!("{}: {err}", owner.describe(display))),
                        Some(eq.as_mut()),
                        &mut staged_warnings,
                    )
                })?;
            if !orientations.is_empty() {
                let mut staged_env = self.environment.clone();
                for orientation in orientations {
                    staged_env
                        .register_pv_orientation(orientation)
                        .map_err(|err| {
                            reject_live_spec(
                                HaresError::Dwelling(format!("{}: {err}", owner.describe(display))),
                                Some(eq.as_mut()),
                                &mut staged_warnings,
                            )
                        })?;
                }
                let mut env_clock = self.clock.clone();
                if env_clock.current_step > 0 {
                    env_clock.current_step -= 1;
                }
                let state = staged_env
                    .update(&env_clock, &self.latest_env.zones)
                    .map_err(|err| {
                        reject_live_spec(err, Some(eq.as_mut()), &mut staged_warnings)
                    })?;
                staged_pv_environment = Some(state);
            }
        }
        let init_env = staged_pv_environment.as_ref().unwrap_or(&self.latest_env);
        if let Err(err) =
            super::initialize_equipment(eq.as_mut(), self.electrical_service, &merged_cfg, init_env)
        {
            let err = wrap_init_error(&merged_cfg.name, err);
            return Err(reject_live_spec(
                err,
                Some(eq.as_mut()),
                &mut staged_warnings,
            ));
        }
        let mut allocated_loop_ids: HashSet<u16> = live_loops.iter().map(|id| id.0).collect();
        allocated_loop_ids.insert(0);
        allocated_loop_ids.insert(hares_equipment::DHW_DEMAND_LOOP.0);
        for loop_id in
            super::loop_allocator::collect_allocated_loop_ids(std::slice::from_ref(&spec))
                .map_err(|err| reject_live_spec(err, Some(eq.as_mut()), &mut staged_warnings))?
        {
            allocated_loop_ids.insert(loop_id);
        }
        // A spec pending autosizing carries its allocated loop id in its
        // parameters until a rebuild writes the typed config; include the
        // parameter mirror so its declared fluid port validates.
        for key in ["loop_id", "boiler_loop_id"] {
            if let Some(id) = spec
                .parameters
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|id| u16::try_from(id).ok())
            {
                allocated_loop_ids.insert(id);
            }
        }
        if let Err(err) = super::validate_equipment_loops(eq.ports(), &allocated_loop_ids) {
            return Err(reject_live_spec(
                err,
                Some(eq.as_mut()),
                &mut staged_warnings,
            ));
        }
        if let Err(err) = self.validate_candidate_ports(eq.as_ref(), replace_name) {
            return Err(reject_live_spec(
                err,
                Some(eq.as_mut()),
                &mut staged_warnings,
            ));
        }
        let (heating_setpoint, cooling_setpoint) = self
            .resolved_spec_setpoints(&spec, &override_root)
            .map_err(|err| reject_live_spec(err, Some(eq.as_mut()), &mut staged_warnings))?;
        Ok(PreparedLiveSpec {
            equipment: eq,
            spec,
            schedule: staged_schedule,
            shared_airflow_updates: shared_airflow.survivor_updates,
            evicted_airflow_m3_s,
            next_equipment_id: planned_next_equipment_id,
            stage_table,
            heating_setpoint,
            cooling_setpoint,
            setpoints_reconciled,
            detached_evicted,
            warnings: staged_warnings,
        })
    }

    pub(super) fn reconcile_removed_roster_schedules(
        &self,
        removed_name: &str,
        removed_equipment: &dyn Equipment,
        schedule: &mut ScheduleTimeSeries,
    ) -> Result<()> {
        let removed_water_heater = removed_equipment.descriptor().end_use == EndUse::WATER_HEATING;
        let removed_wet_appliance =
            is_wet_appliance_name(removed_equipment.descriptor().equipment_type.as_ref())
                || is_wet_appliance_name(&removed_equipment.descriptor().name);
        if !removed_water_heater && !removed_wet_appliance {
            return Ok(());
        }
        let water_heaters = self.live_water_heater_schedules(Some(removed_name));
        let wet_appliances = self.live_wet_appliance_specs(Some(removed_name));
        let previous_water_heaters = self
            .equipment
            .iter()
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .count();
        let wh_count = previous_water_heaters - usize::from(removed_water_heater);
        let pre_period = self.live_pre_period_columns()?;
        hares_input::reconcile_live_water_heater_schedule_infos(
            &water_heaters,
            &wet_appliances,
            wh_count,
            schedule,
            self.environment.schedule_upsample_factor(),
            pre_period.as_deref(),
        )
    }

    pub(super) fn reconcile_removed_end_uses_schedules(
        &self,
        removed_names: &[String],
        removed_water_heaters: usize,
        removed_wet_appliance: bool,
        schedule: &mut ScheduleTimeSeries,
    ) -> Result<()> {
        if removed_water_heaters == 0 && !removed_wet_appliance {
            return Ok(());
        }
        let excluded = |name: &str| removed_names.iter().any(|removed| removed == name);
        let water_heaters = self.live_water_heater_schedules_excluding(excluded);
        let wet_appliances = self.live_wet_appliance_specs_excluding(excluded);
        let previous_water_heaters = self
            .equipment
            .iter()
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .count();
        let wh_count = previous_water_heaters - removed_water_heaters;
        let pre_period = self.live_pre_period_columns()?;
        hares_input::reconcile_live_water_heater_schedule_infos(
            &water_heaters,
            &wet_appliances,
            wh_count,
            schedule,
            self.environment.schedule_upsample_factor(),
            pre_period.as_deref(),
        )
    }

    pub(super) fn reconcile_restored_roster_schedules(
        &self,
        restored_spec: Option<&EquipmentSpec>,
        candidate: &dyn Equipment,
        schedule: &mut ScheduleTimeSeries,
        replace_name: Option<&str>,
    ) -> Result<()> {
        let grown_water_heater = candidate.descriptor().end_use == EndUse::WATER_HEATING;
        let grown_wet_appliance =
            is_wet_appliance_name(candidate.descriptor().equipment_type.as_ref())
                || is_wet_appliance_name(&candidate.descriptor().name);
        let replaced = replace_name.and_then(|name| {
            self.equipment
                .iter()
                .find(|eq| eq.descriptor().name == name)
        });
        let replaced_water_heaters = replaced
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .map_or(0, |_| 1);
        let replaced_wet_appliance = replaced.is_some_and(|eq| {
            let desc = eq.descriptor();
            is_wet_appliance_name(desc.equipment_type.as_ref()) || is_wet_appliance_name(&desc.name)
        });
        if !grown_water_heater
            && !grown_wet_appliance
            && replaced_water_heaters == 0
            && !replaced_wet_appliance
        {
            return Ok(());
        }
        let mut water_heaters: Vec<WaterHeaterScheduleInfo> = self
            .equipment
            .iter()
            .filter(|eq| {
                replace_name.is_none_or(|name| eq.descriptor().name != name)
                    && eq.descriptor().end_use == EndUse::WATER_HEATING
            })
            .filter_map(|eq| self.survivor_water_heater_schedule_info(eq.as_ref()))
            .collect();
        let mut wet_appliances = self.live_wet_appliance_specs(replace_name);
        if let Some(spec) = restored_spec {
            if grown_water_heater {
                water_heaters.push(hares_input::water_heater_schedule_info(spec));
            }
            if grown_wet_appliance {
                wet_appliances.push(spec.clone());
            }
        } else if grown_water_heater {
            if let Some(info) = Self::equipment_water_heater_schedule_info(candidate) {
                water_heaters.push(info);
            }
        } else if grown_wet_appliance {
            let desc = candidate.descriptor();
            let spec = self
                .specless_wet_appliance_spec_for(candidate)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "wet appliance '{}' has no retained spec or blueprint metadata for \
                         shared hot-water reconciliation; use the spec-backed roster entrance",
                        desc.name
                    ))
                })?;
            wet_appliances.push(spec);
        }
        let previous_water_heaters = self
            .equipment
            .iter()
            .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
            .count();
        let wh_count =
            previous_water_heaters - replaced_water_heaters + usize::from(grown_water_heater);
        let pre_period = self.live_pre_period_columns()?;
        hares_input::reconcile_live_water_heater_schedule_infos(
            &water_heaters,
            &wet_appliances,
            wh_count,
            schedule,
            self.environment.schedule_upsample_factor(),
            pre_period.as_deref(),
        )
    }

    fn plan_spec_add(
        &self,
        prepared: &PreparedLiveSpec,
    ) -> std::result::Result<
        (super::roster::ActorRosterChange, super::roster::RosterPlan),
        HaresError,
    > {
        let mut change = self.actor_change(vec![true; self.actors.len()]);
        self.seed_built_in_actors(
            &mut change,
            std::slice::from_ref(&prepared.equipment),
            self.tariff_evaluator.as_ref(),
            &[],
            None,
            None,
        )?;
        self.check_actor_change_rng_pairs(&change)?;
        let mut equipment = self.equipment_refs();
        equipment.push(prepared.equipment.as_ref());
        let plan = self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
        Ok((change, plan))
    }

    pub(super) fn validate_surviving_indirect_tanks(
        &self,
        equipment: &[&dyn Equipment],
    ) -> Result<()> {
        let boiler_loops: HashSet<LoopId> = equipment
            .iter()
            .filter(|eq| {
                matches!(
                    eq.descriptor().equipment_type.as_ref(),
                    "Gas Boiler" | "Electric Boiler"
                )
            })
            .flat_map(|eq| eq.ports())
            .filter_map(|decl| decl.loop_id)
            .collect();
        let current_boiler_loops = self.live_boiler_loops(None);
        for tank in equipment
            .iter()
            .filter(|eq| eq.descriptor().equipment_type.as_ref() == "Indirect Tank")
        {
            for loop_id in tank
                .ports()
                .iter()
                .filter_map(|decl| decl.loop_id)
                .filter(|id| *id != hares_equipment::DHW_DEMAND_LOOP)
            {
                if !boiler_loops.contains(&loop_id) {
                    // A legacy assembly may already carry an unwired tank on
                    // its own allocated loop. Unrelated later changes remain
                    // valid; only a change that introduces that tank or
                    // strands it by removing its boiler fails closed.
                    let already_uncoupled = self.equipment.iter().any(|current| {
                        current.descriptor().name == tank.descriptor().name
                            && current.descriptor().id == tank.descriptor().id
                            && current
                                .ports()
                                .iter()
                                .any(|decl| decl.loop_id == Some(loop_id))
                            && !current_boiler_loops.contains(&loop_id)
                    });
                    if already_uncoupled {
                        continue;
                    }
                    return Err(HaresError::Dwelling(format!(
                        "equipment '{}' (Indirect Tank) names boiler fluid loop {} which no \
                         live boiler in the replacement roster declares",
                        tank.descriptor().name,
                        loop_id.0
                    )));
                }
            }
        }
        Ok(())
    }

    fn plan_spec_replace(
        &self,
        prepared: &PreparedLiveSpec,
        pos: usize,
        name: &str,
        policy: StateTransferPolicy,
    ) -> std::result::Result<
        (super::roster::ActorRosterChange, super::roster::RosterPlan),
        HaresError,
    > {
        let candidate = prepared.equipment.as_ref();
        let seed_unchanged = self.equipment[pos].actor_seed() == candidate.actor_seed();
        let mut equipment = self.equipment_refs();
        equipment[pos] = candidate;
        let mut change = self.equipment_change_actors(&equipment, |actor| {
            seed_unchanged
                || !self.auto_registered_actor_names.contains(actor.name())
                || !actor
                    .dispatch_targets()
                    .iter()
                    .any(|t| matches!(&t.target, hares_control::DispatchTarget::ByName(n) if **n == *name))
        });
        let rebuilt = super::state_transfer::rebuilt_actor_predecessors(
            &self.actors,
            &change.keep,
            &self.auto_registered_actor_names,
            policy,
        );
        self.seed_built_in_actors(
            &mut change,
            std::slice::from_ref(&prepared.equipment),
            self.tariff_evaluator.as_ref(),
            &rebuilt,
            Some(name),
            self.equipment[pos].actor_seed(),
        )?;
        let plan = self.plan_roster_caches(&equipment, &change.prospective(&self.actors))?;
        Ok((change, plan))
    }

    fn commit_spec_add(
        &mut self,
        mut prepared: PreparedLiveSpec,
        change: super::roster::ActorRosterChange,
        plan: super::roster::RosterPlan,
    ) {
        prepared.equipment.drain_warnings(&mut prepared.warnings);
        prepared.equipment.mark_initialized();
        let display_name = prepared.equipment.descriptor().name.clone();
        let stage_table = prepared.stage_table.take();
        let entry = ResolvedEquipment::from_equipment(
            prepared.equipment.as_ref(),
            prepared.heating_setpoint,
            prepared.cooling_setpoint,
        );
        self.next_equipment_id = prepared.next_equipment_id;
        for warning in prepared.warnings {
            self.warnings.push_warning(warning);
        }
        for update in prepared.shared_airflow_updates {
            self.equipment[update.equipment_index]
                .set_shared_design_airflow_m3_s(update.design_airflow_m3_s);
        }
        self.live_equipment_override_roots
            .insert(display_name.clone(), self.local_override_root());
        self.live_equipment_specs
            .insert(display_name.clone(), prepared.spec);
        self.equipment.push(prepared.equipment);
        self.resolved.equipment.push(entry);
        *self.environment.schedule_mut() = prepared.schedule;
        self.setpoints_reconciled_by_equipment
            .insert(display_name.clone(), prepared.setpoints_reconciled);
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        if let Some(table) = stage_table {
            self.hvac_stage_tables.insert(display_name, table);
        }
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
    }

    fn commit_spec_replace(
        &mut self,
        mut prepared: PreparedLiveSpec,
        pos: usize,
        name: &str,
        policy: StateTransferPolicy,
        change: super::roster::ActorRosterChange,
        plan: super::roster::RosterPlan,
    ) -> Box<dyn Equipment> {
        let mut drained: Vec<Warning> = Vec::new();
        self.equipment[pos].drain_warnings(&mut drained);
        if self.clock.current_step > 0 {
            for warning in &mut drained {
                warning.step_index = Some(self.clock.current_step);
            }
        }
        drained.extend(prepared.warnings);
        prepared.equipment.drain_warnings(&mut drained);
        prepared.equipment.mark_initialized();
        let new_display_name = prepared.equipment.descriptor().name.clone();
        let stage_table = prepared.stage_table.take();
        let mut entry = ResolvedEquipment::from_equipment(
            prepared.equipment.as_ref(),
            prepared.heating_setpoint,
            prepared.cooling_setpoint,
        );
        // Preserved HVAC continuity carries the donor's live setpoint schedule
        // sources on the axes both donor and replacement serve, so the
        // resolved provenance reports those same sources rather than the
        // incoming spec's shadowed ones. An axis the donor does not serve
        // keeps the incoming spec's own provenance.
        if let Some(previous) = self.resolved.equipment.get(pos) {
            super::state_transfer::apply_preserved_hvac_provenance(
                &mut entry,
                previous,
                self.equipment[pos].thermostat_axes(),
                prepared.equipment.thermostat_axes(),
                policy,
            );
        }

        self.next_equipment_id = prepared.next_equipment_id;
        for warning in drained {
            self.warnings.push_warning(warning);
        }
        for update in prepared.shared_airflow_updates {
            self.equipment[update.equipment_index]
                .set_shared_design_airflow_m3_s(update.design_airflow_m3_s);
        }
        self.live_equipment_override_roots.remove(name);
        self.live_equipment_override_roots
            .insert(new_display_name.clone(), self.local_override_root());
        self.live_equipment_specs.remove(name);
        self.live_equipment_specs
            .insert(new_display_name.clone(), prepared.spec);
        let mut old = std::mem::replace(&mut self.equipment[pos], prepared.equipment);
        if let Some(airflow_m3_s) = prepared.evicted_airflow_m3_s {
            old.set_shared_design_airflow_m3_s(airflow_m3_s);
        }
        let old = match prepared.detached_evicted.take() {
            Some(attachment) => attach_roster_schedule(old, attachment),
            None => old,
        };
        self.hvac_stage_tables.remove(name);
        self.multi_head_stage_tables.remove(name);
        self.multi_head_stage_tables.remove(&new_display_name);
        self.resolved.equipment[pos] = entry;
        *self.environment.schedule_mut() = prepared.schedule;
        if self.setpoints_reconciled_by_equipment.contains_key(name) && new_display_name != name {
            self.setpoints_reconciled_by_equipment.remove(name);
        }
        self.setpoints_reconciled_by_equipment
            .insert(new_display_name.clone(), prepared.setpoints_reconciled);
        self.commit_actor_change(change);
        self.install_roster_caches(plan);
        if let Some(table) = stage_table {
            self.hvac_stage_tables.insert(new_display_name, table);
        }
        self.snapshot_equipment_entry(pos);
        self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        old
    }
}

#[cfg(test)]
mod tests {
    use hares_types::{HaresError, Warning};

    use super::{reject_live_spec, wrap_init_error};

    /// The init-failure wrapper keeps a typed invalid-parameter error as its
    /// own cause and adds equipment context to every other failure.
    #[test]
    fn wrap_init_error_preserves_typed_parameter_failures_and_contextualizes_others() {
        let typed = HaresError::InvalidEquipmentParameter {
            equipment: "Boiler".to_string(),
            key: "capacity_w".to_string(),
            reason: "must be positive".to_string(),
        };
        assert_eq!(wrap_init_error("Boiler", typed.clone()), typed);

        let wrapped = wrap_init_error("Boiler", HaresError::Equipment("bad init".to_string()));
        let message = wrapped.to_string();
        assert!(
            message.contains("equipment 'Boiler' init failed") && message.contains("bad init"),
            "the wrapper adds the equipment and init context: {message}"
        );
    }

    /// A rejected live spec carries its staged candidate warnings on the
    /// `RejectedEquipment` error rather than leaking them into the run log.
    #[test]
    fn reject_live_spec_wraps_the_reason_and_carries_candidate_warnings() {
        let mut staged = vec![Warning::new("schedule", "candidate warning")];
        let err = reject_live_spec(
            HaresError::Dwelling("rejected".to_string()),
            None,
            &mut staged,
        );
        match err {
            HaresError::RejectedEquipment { reason, warnings } => {
                assert_eq!(*reason, HaresError::Dwelling("rejected".to_string()));
                assert_eq!(warnings.len(), 1);
                assert!(warnings[0].contains("candidate warning"));
            }
            other => panic!("expected RejectedEquipment, got: {other:?}"),
        }
    }
}
