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
pub struct BatchObservationPlan {
    fields: Vec<String>,
    field_units: Vec<Unit>,
    dwelling_plans: Vec<ObservationPlan>,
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
}

impl std::fmt::Debug for FleetObservationPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetObservationPlan")
            .field("fleet_id", &self.fleet_id)
            .field("batch", &self.inner)
            .finish()
    }
}
