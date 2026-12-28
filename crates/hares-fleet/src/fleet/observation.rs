//! The fleet's shared observation layout: one ordered field list resolved
//! against every home, so a heterogeneous roster writes one row shape into
//! one output buffer.
//!
//! Homes in a fleet carry different equipment: one has a battery, another
//! has PV, a third has neither. Resolving the fleet's fields once per home
//! through `hares-core`'s single field resolver lets a requested channel
//! that only some homes carry still produce one layout: the homes that
//! carry it read their own state, and the homes that do not write the
//! channel's declared placeholder (0.0 for an absent power channel, NaN
//! for an absent state channel). A field no home carries is refused,
//! naming it, because that is a misspelled or unknown name rather than a
//! heterogeneous roster.

use std::sync::Arc;

use hares_core::{Dwelling, FieldBinding, MissingFieldPolicy, ObservationPlan};
use hares_types::Unit;

use super::{FleetError, Result, SteppableFleet};

/// One field list resolved against every dwelling of a fleet: the shared
/// observation layout a batch step fills row by row.
#[derive(Clone)]
pub struct BatchObservationPlan {
    fields: Vec<String>,
    field_units: Vec<Unit>,
    dwelling_plans: Vec<ObservationPlan>,
    dwelling_bldg_ids: Vec<i64>,
}

impl BatchObservationPlan {
    /// Resolves `fields` against every dwelling under
    /// [`MissingFieldPolicy::NaN`], so a channel only some homes carry
    /// still yields one layout for the whole fleet.
    ///
    /// Each field must resolve on at least one dwelling: a name that
    /// resolves nowhere (a typo, an unknown end use or heat-flow pathway,
    /// or a channel no home carries) is refused, naming it. An actor
    /// telemetry channel must resolve on every dwelling, because the
    /// resolver refuses a name no actor publishes and the plan carries no
    /// placeholder for an actor channel. Every dwelling's plan keeps the
    /// field's declared [`Unit`].
    ///
    /// # Errors
    ///
    /// [`FleetError::EmptyObservationPlanDwellings`] for an empty roster,
    /// [`FleetError::ObservationPlanRejected`] naming the dwelling whose
    /// plan refuses a field, and
    /// [`FleetError::UnresolvedObservationField`] naming the field no
    /// dwelling carries.
    pub fn compile(dwellings: &[Dwelling], fields: &[String]) -> Result<Self> {
        if dwellings.is_empty() {
            return Err(FleetError::EmptyObservationPlanDwellings);
        }
        let mut dwelling_plans: Vec<ObservationPlan> = Vec::with_capacity(dwellings.len());
        let mut dwelling_bldg_ids: Vec<i64> = Vec::with_capacity(dwellings.len());
        let mut resolved_anywhere = vec![false; fields.len()];
        let mut warned = hares_core::ObservationWarnOnce::default();
        for (index, dwelling) in dwellings.iter().enumerate() {
            let plan = dwelling
                .observation_plan_with_policy_and_warn(fields, MissingFieldPolicy::NaN, &mut warned)
                .map_err(|source| FleetError::ObservationPlanRejected {
                    index,
                    bldg_id: dwelling.bldg_id,
                    source,
                })?;
            for (resolved, binding) in resolved_anywhere.iter_mut().zip(plan.field_bindings()) {
                *resolved |= binding == FieldBinding::Bound;
            }
            if let Some(first) = dwelling_plans.first() {
                debug_assert_eq!(
                    plan.field_units(),
                    first.field_units(),
                    "a field's declared unit cannot depend on which dwelling resolved it"
                );
            }
            dwelling_plans.push(plan);
            dwelling_bldg_ids.push(dwelling.bldg_id);
        }
        if let Some(position) = resolved_anywhere.iter().position(|resolved| !resolved) {
            return Err(FleetError::UnresolvedObservationField {
                field: fields[position].clone(),
            });
        }
        let field_units = dwelling_plans[0].field_units();
        Ok(Self {
            fields: fields.to_vec(),
            field_units,
            dwelling_plans,
            dwelling_bldg_ids,
        })
    }

    /// The number of dwellings the plan resolves against.
    #[must_use]
    pub fn n_dwellings(&self) -> usize {
        self.dwelling_plans.len()
    }

    /// The number of fields each observed row fills.
    #[must_use]
    pub fn n_fields(&self) -> usize {
        self.fields.len()
    }

    /// The plan's field list, in plan order.
    #[must_use]
    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// The fields' units, in plan order: the same declared metadata on
    /// every dwelling's plan, whatever a home carries.
    #[must_use]
    pub fn field_units(&self) -> &[Unit] {
        &self.field_units
    }

    /// One plan per dwelling, in fleet order: the executor a batch step
    /// hands each home's row to.
    #[must_use]
    pub fn dwelling_plans(&self) -> &[ObservationPlan] {
        &self.dwelling_plans
    }

    /// Whether at least one dwelling's plan carries a thermal-epoch
    /// requirement: the condition that makes
    /// [`Self::check_thermal_epochs`] able to reject an epoch mismatch. A
    /// false guard means every plan passes any topology age for a
    /// roster-length epoch slice, while a slice-length mismatch still fails
    /// closed.
    #[must_use]
    pub fn has_thermal_epoch_guard(&self) -> bool {
        self.dwelling_plans
            .iter()
            .any(|plan| plan.required_thermal_epoch().is_some())
    }

    /// Every dwelling plan's required thermal epoch, in fleet order:
    /// `Some(epoch)` for a home whose plan binds a mass node, `None` for
    /// a home whose plan reads only patch-independent channels.
    #[must_use]
    pub fn required_thermal_epochs(&self) -> Vec<Option<u64>> {
        self.dwelling_plans
            .iter()
            .map(ObservationPlan::required_thermal_epoch)
            .collect()
    }

    /// Restamps every dwelling plan's required thermal epoch metadata from
    /// `thermal_epochs`, in fleet order, for plans freshly rebuilt or
    /// re-resolved against a new topology. Restamping updates epoch metadata
    /// only and never rebinds mass-node indices. Plans that bind no mass node
    /// stay unstamped whatever their entry says.
    ///
    /// # Errors
    ///
    /// [`FleetError::ObservationThermalEpochLength`] when `thermal_epochs`
    /// does not hold one entry per dwelling, naming both counts.
    pub fn with_thermal_epochs(mut self, thermal_epochs: &[u64]) -> Result<Self> {
        if thermal_epochs.len() != self.dwelling_plans.len() {
            return Err(FleetError::ObservationThermalEpochLength {
                expected: self.dwelling_plans.len(),
                got: thermal_epochs.len(),
            });
        }
        self.dwelling_plans = self
            .dwelling_plans
            .into_iter()
            .zip(thermal_epochs)
            .map(|(plan, &epoch)| plan.with_thermal_epoch(epoch))
            .collect();
        Ok(self)
    }

    /// Fails closed when any mass-node-binding dwelling plan predates the
    /// fleet's current thermal topology. `current_epochs` is indexed in
    /// fleet order; homes whose plan binds no mass node pass at any
    /// epoch, so an envelope patch that touched only other homes' shells
    /// leaves those reads valid.
    ///
    /// # Errors
    ///
    /// [`FleetError::ObservationThermalEpochLength`] when `current_epochs`
    /// does not hold one entry per dwelling, naming both counts, or
    /// [`FleetError::ObservationThermalEpochMismatch`] naming the mismatched
    /// dwelling's `bldg_id`, roster index, required epoch, and current epoch.
    pub fn check_thermal_epochs(&self, current_epochs: &[u64]) -> Result<()> {
        if current_epochs.len() != self.dwelling_plans.len() {
            return Err(FleetError::ObservationThermalEpochLength {
                expected: self.dwelling_plans.len(),
                got: current_epochs.len(),
            });
        }
        for (index, (plan, &current)) in self.dwelling_plans.iter().zip(current_epochs).enumerate()
        {
            let Some(required) = plan.required_thermal_epoch() else {
                continue;
            };
            if required != current {
                return Err(FleetError::ObservationThermalEpochMismatch {
                    index,
                    bldg_id: self.dwelling_bldg_ids[index],
                    required_epoch: required,
                    current_epoch: current,
                });
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for BatchObservationPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchObservationPlan")
            .field("n_dwellings", &self.n_dwellings())
            .field("n_fields", &self.n_fields())
            .field("fields", &self.fields)
            .finish()
    }
}

impl SteppableFleet {
    /// Compiles the fleet's shared observation layout for `fields`: one
    /// [`ObservationPlan`] per dwelling, all filling the same ordered row.
    ///
    /// A channel only some homes carry still yields one layout: those
    /// homes read their state and the others write the channel's
    /// placeholder. A field no home carries is refused, naming it.
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet, [`FleetError::EmptyObservationPlanDwellings`] for a fleet
    /// with no homes, [`FleetError::ObservationPlanRejected`] naming the
    /// dwelling whose plan refuses a field, and
    /// [`FleetError::UnresolvedObservationField`] naming the field no
    /// dwelling carries.
    pub fn observation_plan(&self, fields: &[String]) -> Result<FleetObservationPlan> {
        self.check_not_poisoned()?;
        let plan = BatchObservationPlan::compile(&self.dwellings, fields)?;
        Ok(FleetObservationPlan::new(self.fleet_id, plan))
    }
}

/// A [`BatchObservationPlan`] stamped with the identity of the fleet it was
/// compiled over, so a plan fills only the roster it resolved its fields
/// against.
pub struct FleetObservationPlan {
    fleet_id: u64,
    inner: Arc<BatchObservationPlan>,
}

impl FleetObservationPlan {
    /// Stamps `plan` with `fleet_id`: the identity of the fleet the plan
    /// was compiled over.
    pub(super) fn new(fleet_id: u64, plan: BatchObservationPlan) -> Self {
        Self {
            fleet_id,
            inner: Arc::new(plan),
        }
    }

    /// The process-unique identity of the fleet the plan was compiled
    /// over.
    #[must_use]
    pub fn fleet_id(&self) -> u64 {
        self.fleet_id
    }

    /// The compiled layout carried by this plan.
    #[must_use]
    pub fn batch(&self) -> &BatchObservationPlan {
        &self.inner
    }

    /// Checks that this plan was compiled over `fleet`: a plan fills only
    /// the roster it resolved its fields against, so offering it to
    /// another fleet must fail rather than read the wrong homes.
    ///
    /// # Errors
    ///
    /// [`FleetError::PlanFleetMismatch`] naming the plan's fleet and the
    /// offered fleet.
    pub fn check_fleet(&self, fleet: &SteppableFleet) -> Result<()> {
        if self.fleet_id == fleet.fleet_id {
            Ok(())
        } else {
            Err(FleetError::PlanFleetMismatch {
                plan: self.fleet_id,
                fleet: fleet.fleet_id,
            })
        }
    }

    /// Whether at least one home's plan carries a thermal-epoch
    /// requirement: the condition that makes the fleet epoch check able to
    /// reject an epoch mismatch. A false guard still fails closed on a
    /// slice-length mismatch.
    #[must_use]
    pub fn has_thermal_epoch_guard(&self) -> bool {
        self.inner.has_thermal_epoch_guard()
    }

    /// Every home's plan's required thermal epoch, in fleet order.
    #[must_use]
    pub fn required_thermal_epochs(&self) -> Vec<Option<u64>> {
        self.inner.required_thermal_epochs()
    }

    /// Restamps every home's plan's required thermal epoch metadata from
    /// `thermal_epochs`, in fleet order; see
    /// [`BatchObservationPlan::with_thermal_epochs`].
    ///
    /// # Errors
    ///
    /// [`FleetError::ObservationThermalEpochLength`] when `thermal_epochs`
    /// does not hold one entry per dwelling, naming both counts.
    pub fn with_thermal_epochs(self, thermal_epochs: &[u64]) -> Result<Self> {
        Ok(Self {
            fleet_id: self.fleet_id,
            inner: Arc::new(Arc::unwrap_or_clone(self.inner).with_thermal_epochs(thermal_epochs)?),
        })
    }

    /// Fails closed when any mass-node-binding home's plan predates its
    /// current thermal topology; see
    /// [`BatchObservationPlan::check_thermal_epochs`].
    ///
    /// # Errors
    ///
    /// [`FleetError::ObservationThermalEpochLength`] when `current_epochs`
    /// does not hold one entry per dwelling, naming both counts, or
    /// [`FleetError::ObservationThermalEpochMismatch`] naming the mismatched
    /// dwelling's `bldg_id`, roster index, and epochs.
    pub fn check_thermal_epochs(&self, current_epochs: &[u64]) -> Result<()> {
        self.inner.check_thermal_epochs(current_epochs)
    }
}

impl std::fmt::Debug for FleetObservationPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetObservationPlan")
            .field("fleet_id", &self.fleet_id)
            .field("batch", &self.inner)
            .finish()
    }
}
