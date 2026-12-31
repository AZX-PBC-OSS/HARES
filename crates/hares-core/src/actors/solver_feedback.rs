//! SolverFeedbackActor: bridges the thermal solver to ideal-capacity equipment.
//!
//! Collects ideal capacity targets from equipment (via `ideal_target()`,
//! `ideal_band_targets()`, or the multi-target `ideal_targets()`), calls the
//! solver to back-compute the required capacity, and dispatches
//! `IdealCapacity` or zone-scoped `IdealCapacityForZone` signals through the
//! standard Actor::decide() interface.
//!
//! Uses equipment indices internally and pre-cached `DispatchTarget`s
//! (set once via `set_dispatch_targets()`) to minimize per-step work.
//! `decide()` clones cached `DispatchTarget`s (cheap Arc refcount bump).

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_envelope::{IdealCapacityRequest, IdealCapacityTarget, ThermalSolver};
use hares_equipment::{Equipment, IdealTarget, IdealZonePreview};
use hares_types::{
    ControlSignal, EnvironmentState, HaresError, IdealZoneCapacity, TelemetryField, ThermostatAxis,
    ZoneId,
};

use crate::Actor;
use crate::dwelling::Result;
use crate::dwelling::sequential_hvac::SequentialDeliveryScales;

/// Maps one equipment's ideal targets to a typed solver request, preserving
/// the band-first precedence and the thermostat-axis mapping shared by the
/// joint and single-zone solver branches.
fn typed_ideal_request(equipment: &dyn Equipment) -> Option<IdealCapacityRequest> {
    if let Some((zone, heating_c, cooling_c)) = equipment.ideal_band_targets() {
        return Some(IdealCapacityRequest::band(zone, heating_c, cooling_c));
    }
    equipment.ideal_target().map(|(zone, target_c)| {
        let target = match equipment.thermostat_axes() {
            Some(hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Heating)) => {
                IdealCapacityTarget::Heating(target_c)
            }
            Some(hares_types::ThermostatAxes::One(hares_types::ThermostatAxis::Cooling)) => {
                IdealCapacityTarget::Cooling(target_c)
            }
            _ => IdealCapacityTarget::Fixed(target_c),
        };
        IdealCapacityRequest { zone, target }
    })
}

/// Selects the equipment target temperature reported with a solved capacity:
/// a negative band capacity is cooling and selects the cooling bound, while a
/// non-negative band capacity selects the heating bound.
fn pending_target_c(target: IdealCapacityTarget, solved_capacity_w: f64) -> f64 {
    match target {
        IdealCapacityTarget::Band { cooling_c, .. } if solved_capacity_w < 0.0 => cooling_c,
        IdealCapacityTarget::Band { heating_c, .. } => heating_c,
        IdealCapacityTarget::Heating(heating_c) => heating_c,
        IdealCapacityTarget::Cooling(cooling_c) => cooling_c,
        IdealCapacityTarget::Fixed(target_c) => target_c,
    }
}

/// One queued ideal-capacity dispatch, resolved by the joint solve.
#[derive(Clone, Copy, Debug)]
struct PendingIdealCapacity {
    /// Equipment-vector index the signal targets.
    equipment_index: usize,
    /// Zone for a multi-target equipment's zone-scoped signal; `None` for
    /// the legacy scalar `IdealCapacity` signal.
    zone: Option<ZoneId>,
    /// Target temperature the solve was sized against.
    target_c: f64,
    /// Solved capacity [W] after any sequential scaling.
    capacity_w: f64,
    /// Whether the solver returned a degraded last-good fallback.
    degraded: bool,
}

/// Actor that bridges the thermal solver back-solve to ideal-capacity equipment.
///
/// Stored as a typed field on `Dwelling` (not in the generic `actors` Vec)
/// so the dwelling can call `collect_and_solve()` with typed access before
/// the actor decision phase.
pub struct SolverFeedbackActor {
    /// Pre-allocated buffer for pending ideal capacity dispatches.
    pending: Vec<PendingIdealCapacity>,
    /// Pre-cached dispatch targets indexed by equipment position.
    /// Set once at init via `set_dispatch_targets()`, avoids per-step name cloning.
    dispatch_targets: Vec<DispatchTarget>,
    /// Per-equipment sequential-allocation delivery scales, indexed by
    /// equipment position and split by thermostat axis. A sequential group
    /// member's solved capacity is multiplied by the active axis's
    /// `real_load_scale * share` before the delivery predicate sees it; a unit
    /// outside that axis's plan keeps scale `1.0`. Set once per roster freeze;
    /// empty means no scaling.
    sequential_delivery_scales: Vec<SequentialDeliveryScales>,
    /// Reusable per-step ideal-capacity request list (unique requests are
    /// deduplicated by the solver, which also rejects same-zone conflicts).
    requests: Vec<IdealCapacityRequest>,
    /// Equipment index parallel to `requests`.
    request_equipment: Vec<usize>,
    /// Reusable unique `(zone, capacity)` result buffer from the joint solve.
    solved_capacities: Vec<(ZoneId, f64)>,
    /// Reusable per-step target scratch filled by multi-target equipment.
    ideal_targets_scratch: Vec<IdealTarget>,
}

impl SolverFeedbackActor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4),
            dispatch_targets: Vec::new(),
            sequential_delivery_scales: Vec::new(),
            requests: Vec::with_capacity(4),
            request_equipment: Vec::with_capacity(4),
            solved_capacities: Vec::with_capacity(4),
            ideal_targets_scratch: Vec::with_capacity(4),
        }
    }

    /// Set pre-cached dispatch targets indexed by equipment position.
    /// Called by the dwelling when equipment changes.
    pub fn set_dispatch_targets(&mut self, targets: Vec<DispatchTarget>) {
        self.dispatch_targets = targets;
    }

    /// Set the per-equipment sequential-allocation delivery scales indexed by
    /// equipment position. Called by the dwelling at every roster freeze so
    /// the delivery predicate evaluates a sequential member against its own
    /// active-axis share rather than the whole solved load.
    pub(crate) fn set_sequential_delivery_scales(&mut self, scales: Vec<SequentialDeliveryScales>) {
        self.sequential_delivery_scales = scales;
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
    }

    fn push_pending(&mut self, entry: PendingIdealCapacity) {
        self.pending.push(entry);
    }

    /// Collect ideal targets from equipment and solve for capacities.
    ///
    /// For each equipment with an ideal target or comfort band, calls the
    /// solver to compute the required capacity and queues it for dispatch.
    /// A non-degenerate band resolves its heating bound first and its cooling
    /// bound when the heating solve is not positive. After solving, checks
    /// whether the solver declared the capacity as degraded (last-good
    /// fallback) and records the flag.
    pub fn collect_and_solve(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        solver: &mut ThermalSolver,
    ) -> Result<()> {
        self.collect_ideal_capacities_only(equipment, solver)
    }

    /// Re-solve only the ideal-capacity targets.
    ///
    /// The step pipeline's rare post-Step-2a actor-override reconciliation
    /// calls this to re-size the ideal solve under the corrected window
    /// state, then dispatches through [`Self::decide_ideal_capacities_only`].
    ///
    /// Multi-zone solvers solve all active targets jointly so conductive
    /// partitions and doorway mixing are accounted for in one step; identical
    /// duplicate same-zone targets deduplicate in the solver, while
    /// conflicting targets fail closed and leave no pending dispatch.
    ///
    /// Single-zone solvers resolve each unit independently through the
    /// directed scalar path without cross-unit merging or conflict rejection.
    pub fn collect_ideal_capacities_only(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        solver: &mut ThermalSolver,
    ) -> Result<()> {
        self.clear_pending();
        self.requests.clear();
        self.request_equipment.clear();
        self.solved_capacities.clear();
        let multi_zone_solve = solver.is_multi_zone();
        for (idx, eq) in equipment.iter().enumerate() {
            if eq.has_multiple_ideal_targets() {
                if !multi_zone_solve {
                    return Err(HaresError::Control(format!(
                        "multi-target equipment '{}' requires the multi-zone ideal-capacity \
                         solver; a single-zone solve cannot resolve its per-zone targets",
                        eq.descriptor().name
                    )));
                }
                self.ideal_targets_scratch.clear();
                eq.ideal_targets(&mut self.ideal_targets_scratch);
                for target in &self.ideal_targets_scratch {
                    let request_target = match target.axis {
                        ThermostatAxis::Heating => IdealCapacityTarget::Heating(target.target_c),
                        ThermostatAxis::Cooling => IdealCapacityTarget::Cooling(target.target_c),
                    };
                    self.requests.push(IdealCapacityRequest {
                        zone: target.zone,
                        target: request_target,
                    });
                    self.request_equipment.push(idx);
                }
            } else if let Some(request) = typed_ideal_request(eq.as_ref()) {
                self.requests.push(request);
                self.request_equipment.push(idx);
            }
        }
        if !multi_zone_solve {
            // Single-zone fast path: per-unit ordering and target selection
            // stay as before, while the typed directed solve skips roots the
            // exact free-float projection proves non-delivering. Multiple
            // units on the one zone with different targets (for example a
            // staged backup) still each resolve through the scalar tail.
            self.requests.clear();
            self.request_equipment.clear();
            for (idx, eq) in equipment.iter().enumerate() {
                let Some(request) = typed_ideal_request(eq.as_ref()) else {
                    continue;
                };
                let solved_capacity_w =
                    solver.solve_ideal_capacity_for_target_directed(request.zone, request.target);
                self.push_pending_dispatch(
                    solver,
                    idx,
                    request.zone,
                    request.target,
                    solved_capacity_w,
                    None,
                )?;
            }
            return Ok(());
        }
        if self.requests.is_empty() {
            return Ok(());
        }
        solver
            .solve_ideal_capacities_for_targets(&self.requests, &mut self.solved_capacities)
            .map_err(|err| HaresError::Control(format!("ideal-capacity solve failed: {err}")))?;
        for position in 0..self.requests.len() {
            let request = self.requests[position];
            let idx = self.request_equipment[position];
            let multi_target = equipment[idx].has_multiple_ideal_targets();
            let solved_capacity_w = self.solved_capacity_for_request(equipment, idx, &request)?;
            self.push_pending_dispatch(
                solver,
                idx,
                request.zone,
                request.target,
                solved_capacity_w,
                multi_target.then(|| equipment[idx].descriptor().name.as_str()),
            )?;
        }
        Ok(())
    }

    /// Builds one pending ideal-capacity dispatch entry, applying the shared
    /// target selection, sequential delivery scale, and degraded flag.
    ///
    /// `multi_target_equipment` is the equipment name when the request comes
    /// from a multi-target unit; such units keep the identity sequential scale
    /// and emit a zone-scoped signal.
    fn push_pending_dispatch(
        &mut self,
        solver: &ThermalSolver,
        idx: usize,
        zone: hares_types::ZoneId,
        target: IdealCapacityTarget,
        solved_capacity_w: f64,
        multi_target_equipment: Option<&str>,
    ) -> Result<()> {
        let target_c = pending_target_c(target, solved_capacity_w);
        // A sequential group member is evaluated against its own active-axis
        // share of the real load, not the whole solved load or its share on
        // the other axis. The signed solve selects the only axis whose
        // equipment direction can deliver; an in-band no-call solve remains
        // suppressed by the equipment's target-direction predicate.
        // Multi-target equipment keeps the identity scale: the roster-freeze
        // guard excludes it from sequential groups, and a non-identity scale
        // here is a wiring error rather than a silent rescale.
        let scale = self
            .sequential_delivery_scales
            .get(idx)
            .copied()
            .map_or(1.0, |scales| scales.for_solved_capacity(solved_capacity_w));
        let capacity_w = if let Some(name) = multi_target_equipment {
            if scale != 1.0 {
                return Err(HaresError::Control(format!(
                    "multi-target equipment '{name}' cannot be assigned a non-identity \
                     sequential delivery scale {scale}"
                )));
            }
            solved_capacity_w
        } else {
            solved_capacity_w * scale
        };
        let degraded = solver.zone_capacity_degraded(zone);
        self.push_pending(PendingIdealCapacity {
            equipment_index: idx,
            zone: multi_target_equipment.map(|_| zone),
            target_c,
            capacity_w,
            degraded,
        });
        Ok(())
    }

    /// Resolve one request from the joint result without inventing a zero
    /// capacity when the solver omitted the requested zone.
    fn solved_capacity_for_request(
        &self,
        equipment: &[Box<dyn Equipment>],
        idx: usize,
        request: &IdealCapacityRequest,
    ) -> Result<f64> {
        if let Some((_, capacity_w)) = self
            .solved_capacities
            .iter()
            .find(|(zone, _)| *zone == request.zone)
        {
            return Ok(*capacity_w);
        }
        if equipment[idx].has_multiple_ideal_targets() {
            Err(HaresError::Control(format!(
                "ideal-capacity solve returned no capacity for zone {} required by \
                 multi-target equipment '{}'",
                request.zone.0,
                equipment[idx].descriptor().name
            )))
        } else {
            Err(HaresError::Control(format!(
                "ideal-capacity solve returned no capacity for zone {}",
                request.zone.0
            )))
        }
    }

    /// Returns the capacity a sequential group should allocate for one target.
    /// Multi-zone groups consume the actor's current joint result instead of
    /// recomputing an independent scalar solve; legacy solvers retain their
    /// original scalar call. A missing joint result is a wiring error, not a
    /// zero-capacity fallback.
    pub(crate) fn capacity_for_sequential_target(
        &self,
        solver: &mut ThermalSolver,
        zone: hares_types::ZoneId,
        target_c: f64,
    ) -> Result<f64> {
        if solver.is_multi_zone() {
            return self
                .solved_capacities
                .iter()
                .find(|(solved_zone, _)| *solved_zone == zone)
                .map(|(_, capacity)| *capacity)
                .ok_or_else(|| {
                    HaresError::Control(format!(
                        "joint ideal-capacity solve returned no capacity for zone {} in \
                         sequential delivery",
                        zone.0
                    ))
                });
        }
        Ok(solver.solve_ideal_capacity_for_target(zone, target_c))
    }

    /// Whether any indoor space-conditioning unit will actually deliver this
    /// step: its solved ideal capacity clears `ideal_capacity_has_delivery`
    /// under the unit's current control and override state.
    ///
    /// The natural-ventilation interlock reads this after a solve to decide
    /// whether the open-window solve produced a delivery worth closing the
    /// windows for. A unit the actor forced off, or one whose solve is
    /// suppressed by an outage, lockout, or load fraction, reports `false`.
    #[must_use]
    pub fn any_indoor_hvac_will_deliver(
        &self,
        equipment: &[Box<dyn Equipment>],
        env: &EnvironmentState,
        is_indoor_hvac: &[bool],
    ) -> bool {
        let mut start = 0usize;
        while start < self.pending.len() {
            let idx = self.pending[start].equipment_index;
            let mut end = start + 1;
            while end < self.pending.len() && self.pending[end].equipment_index == idx {
                end += 1;
            }
            let run = &self.pending[start..end];
            let zone_scoped = run.iter().all(|entry| entry.zone.is_some());
            if is_indoor_hvac.get(idx).copied().unwrap_or(false) {
                if zone_scoped {
                    let previews: Vec<IdealZonePreview> = run
                        .iter()
                        .filter_map(|entry| {
                            entry.zone.map(|zone| IdealZonePreview {
                                zone,
                                target_c: entry.target_c,
                                solved_capacity_w: entry.capacity_w,
                            })
                        })
                        .collect();
                    if equipment[idx].ideal_capacities_have_delivery(env, &previews) {
                        return true;
                    }
                } else if run.iter().any(|entry| {
                    equipment[idx].ideal_capacity_has_delivery(
                        env,
                        entry.target_c,
                        entry.capacity_w,
                    )
                }) {
                    return true;
                }
            }
            start = end;
        }
        false
    }

    /// Queue the pending ideal-capacity signals directly into `out`.
    ///
    /// Used by the pipeline's reconciliation path, which has already run the
    /// step's main pass and must dispatch only the re-solved capacities.
    pub fn decide_ideal_capacities_only(&mut self, out: &mut Vec<DispatchRequest>) {
        for entry in self.pending.drain(..) {
            let Some(target) = self.dispatch_targets.get(entry.equipment_index) else {
                tracing::warn!(
                    idx = entry.equipment_index,
                    len = self.dispatch_targets.len(),
                    "dispatch_targets not synced with equipment"
                );
                continue;
            };
            let signal = match entry.zone {
                Some(zone) => ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone,
                    capacity_w: entry.capacity_w,
                    degraded: entry.degraded,
                }),
                None => ControlSignal::IdealCapacity {
                    capacity_w: entry.capacity_w,
                    degraded: entry.degraded,
                },
            };
            // `Schedule` tier matches the central `From<&ControlSignal>
            // for PriorityTier` mapping. Solver feedback operates at the
            // normal schedule level; user overrides and grid DR signals
            // take precedence over solver-computed ideal capacity.
            out.push(DispatchRequest {
                target: target.clone(),
                signal,
                priority: PriorityTier::Schedule,
            });
        }
    }

    /// Test-friendly variant: collect ideal targets and resolve capacities via closure.
    #[cfg(test)]
    pub(crate) fn collect_and_solve_test(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        solve: impl FnMut(hares_types::ZoneId, f64) -> f64,
    ) {
        self.collect_with(equipment, solve);
    }

    /// Test-friendly: directly push a capacity value with its degradation status
    /// into the pending buffer. Used to test degraded-capacity signal propagation
    /// without a real ThermalSolver.
    #[cfg(test)]
    pub(crate) fn push_pending_test(
        &mut self,
        equipment_index: usize,
        capacity_w: f64,
        degraded: bool,
    ) {
        self.push_pending(PendingIdealCapacity {
            equipment_index,
            zone: None,
            target_c: 20.0,
            capacity_w,
            degraded,
        });
    }

    #[cfg(test)]
    fn collect_with(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        mut solve: impl FnMut(hares_types::ZoneId, f64) -> f64,
    ) {
        self.clear_pending();
        for (idx, eq) in equipment.iter().enumerate() {
            if let Some((zone, target_c)) = eq.ideal_target() {
                let capacity_w = solve(zone, target_c);
                self.push_pending(PendingIdealCapacity {
                    equipment_index: idx,
                    zone: None,
                    target_c,
                    capacity_w,
                    degraded: false,
                });
            }
        }
    }
}

impl Default for SolverFeedbackActor {
    fn default() -> Self {
        Self::new()
    }
}

impl Actor for SolverFeedbackActor {
    fn name(&self) -> &str {
        "SolverFeedbackActor"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        self.decide_ideal_capacities_only(out);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hares_control::PriorityTier;
    use hares_types::ControlSignal;

    use super::*;

    fn mock_targets() -> Vec<DispatchTarget> {
        vec![
            DispatchTarget::ByName(Arc::from("HVAC_0")),
            DispatchTarget::ByName(Arc::from("HVAC_1")),
        ]
    }

    #[test]
    fn name_returns_expected_value() {
        let actor = SolverFeedbackActor::new();
        assert_eq!(actor.name(), "SolverFeedbackActor");
    }

    #[test]
    fn decide_produces_correct_dispatch_request() {
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(mock_targets());
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 0,
            zone: None,
            target_c: 20.0,
            capacity_w: 5000.0,
            degraded: false,
        });

        let env = crate::actor::testing::test_env().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].target, DispatchTarget::ByName(Arc::from("HVAC_0")));
        assert_eq!(out[0].priority, PriorityTier::Schedule);
        match &out[0].signal {
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                assert!((*capacity_w - 5000.0).abs() < 1e-9);
                assert!(!degraded);
            }
            _ => panic!("expected IdealCapacity signal"),
        }
    }

    #[test]
    fn decide_drains_pending_buffer() {
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(mock_targets());
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 0,
            zone: None,
            target_c: 20.0,
            capacity_w: 5000.0,
            degraded: false,
        });
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 1,
            zone: None,
            target_c: 26.0,
            capacity_w: -3000.0,
            degraded: false,
        });

        let env = crate::actor::testing::test_env().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert_eq!(out.len(), 2);

        out.clear();
        actor.decide(&env, &mut out);
        assert!(out.is_empty(), "second decide should produce nothing");
    }

    #[test]
    fn decide_with_no_pending_produces_nothing() {
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(mock_targets());

        let env = crate::actor::testing::test_env().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);
        assert!(out.is_empty());
    }

    use std::collections::HashMap;

    use hares_control::DispatchTarget;
    use hares_envelope::{
        OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
    };
    use hares_equipment::EquipmentConfig;
    use hares_types::{
        CoreCapabilities, CoreOutput, EndUse, EnvironmentState, EquipmentDescriptor,
        ExecutionStage, FuelType, OperatingMode, PortDeclaration, PortSlots, Telemetry, ZoneId,
    };
    use nalgebra::DMatrix;

    struct MockIdealEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        target: Option<(ZoneId, f64)>,
        band: Option<(ZoneId, f64, f64)>,
        axes: Option<hares_types::ThermostatAxes>,
        targets: Vec<IdealTarget>,
        expected_solved: Vec<(ZoneId, f64, f64)>,
    }

    impl MockIdealEquipment {
        fn new(
            name: &str,
            target: Option<(ZoneId, f64)>,
            band: Option<(ZoneId, f64, f64)>,
        ) -> Self {
            let zone = target.map(|(z, _)| z).or_else(|| band.map(|(z, _, _)| z));
            Self {
                descriptor: EquipmentDescriptor {
                    id: hares_types::EquipmentId(1),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: std::borrow::Cow::Borrowed("MockIdealEquipment"),
                    zone,
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: hares_types::ControlCapabilities::IDEAL_CAPACITY,
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                target,
                band,
                axes: None,
                targets: Vec::new(),
                expected_solved: Vec::new(),
            }
        }

        fn with_axes(mut self, axes: hares_types::ThermostatAxes) -> Self {
            self.axes = Some(axes);
            self
        }

        fn multi_target(name: &str, targets: Vec<IdealTarget>) -> Self {
            let mut equipment = Self::new(name, None, None);
            equipment.descriptor.zone = None;
            equipment.targets = targets;
            equipment
        }

        fn multi_target_with_expected(
            name: &str,
            targets: Vec<IdealTarget>,
            expected_solved: Vec<(ZoneId, f64, f64)>,
        ) -> Self {
            let mut equipment = Self::multi_target(name, targets);
            equipment.expected_solved = expected_solved;
            equipment
        }
    }

    impl Equipment for MockIdealEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
            OperatingMode::Heating
        }

        fn step(
            &mut self,
            _env: &EnvironmentState,
            _dt: std::time::Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(Vec::new())
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: hares_types::EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.descriptor.id = id;
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn ideal_target(&self) -> Option<(ZoneId, f64)> {
            self.target
        }

        fn ideal_band_targets(&self) -> Option<(ZoneId, f64, f64)> {
            self.band
        }

        fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
            self.axes
        }

        fn has_multiple_ideal_targets(&self) -> bool {
            !self.targets.is_empty()
        }

        fn ideal_targets(&self, out: &mut Vec<IdealTarget>) {
            out.extend_from_slice(&self.targets);
        }

        fn ideal_capacity_has_delivery(
            &self,
            _env: &EnvironmentState,
            target_c: f64,
            solved_capacity_w: f64,
        ) -> bool {
            self.target.is_some_and(|(_, expected_target_c)| {
                expected_target_c == target_c && solved_capacity_w.abs() > 1.0
            })
        }

        fn ideal_capacities_have_delivery(
            &self,
            _env: &EnvironmentState,
            solved: &[IdealZonePreview],
        ) -> bool {
            !self.targets.is_empty()
                && solved.len() == self.expected_solved.len()
                && self
                    .expected_solved
                    .iter()
                    .all(|&(zone, target_c, expected_capacity)| {
                        let Some(target) = self
                            .targets
                            .iter()
                            .find(|target| target.zone == zone && target.target_c == target_c)
                        else {
                            return false;
                        };
                        let expected_sign_ok = match target.axis {
                            ThermostatAxis::Heating => expected_capacity > 0.0,
                            ThermostatAxis::Cooling => expected_capacity < 0.0,
                        };
                        expected_sign_ok
                            && solved.iter().any(|entry| {
                                entry.zone == zone
                                    && entry.target_c == target_c
                                    && (entry.solved_capacity_w - expected_capacity).abs() < 1e-9
                                    && entry.solved_capacity_w.signum()
                                        == expected_capacity.signum()
                            })
                    })
        }
    }

    fn multi_zone_solver(env: &EnvironmentState) -> ThermalSolver {
        let c = 200_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-10.0 / c]);
        let b_c = DMatrix::from_row_slice(1, 2, &[10.0 / c, 1.0 / c]);
        let model = StateSpaceModel::from_continuous(
            &a_c,
            &b_c,
            60.0,
            &OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: vec![],
            },
        )
        .unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            multi_zone: true,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap()
    }

    fn multi_zone_env() -> EnvironmentState {
        let mut env = crate::actor::testing::test_env().zone_temp(20.0).build();
        env.time_res = chrono::Duration::seconds(60);
        env
    }

    fn two_zone_solver(env: &EnvironmentState, multi_zone: bool) -> ThermalSolver {
        let c = 200_000.0;
        let a_c = DMatrix::from_row_slice(2, 2, &[-10.0 / c, 5.0 / c, 5.0 / c, -10.0 / c]);
        let b_c = DMatrix::from_row_slice(2, 3, &[10.0 / c, 1.0 / c, 0.0, 10.0 / c, 0.0, 1.0 / c]);
        let model = StateSpaceModel::from_continuous(
            &a_c,
            &b_c,
            60.0,
            &OutputMapping {
                output_count: 2,
                node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
                input_to_output: vec![],
            },
        )
        .unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c), (ZoneId(2), c)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            multi_zone,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap()
    }

    #[test]
    fn single_zone_furnace_and_ac_skip_the_non_delivering_heating_root() {
        use hares_types::{ThermostatAxes, ThermostatAxis};

        let mut env = multi_zone_env();
        env.zones[0].temperature_c = 26.0;
        env.zones.push(hares_types::ZoneState {
            id: ZoneId(2),
            temperature_c: 26.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        let mut solver = two_zone_solver(&env, false);
        let ports = PortSlots {
            thermal: vec![
                hares_types::ThermalAccumulator::new(ZoneId(1)),
                hares_types::ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let mut reference = solver.clone();
        let expected_ac = reference.solve_ideal_capacity_for_target(ZoneId(1), 25.0);

        let furnace = MockIdealEquipment::new("furnace", Some((ZoneId(1), 21.0)), None)
            .with_axes(ThermostatAxes::One(ThermostatAxis::Heating));
        let ac = MockIdealEquipment::new("ac", Some((ZoneId(1), 25.0)), None)
            .with_axes(ThermostatAxes::One(ThermostatAxis::Cooling));
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(furnace), Box::new(ac)];
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(vec![
            DispatchTarget::ByName(Arc::from("furnace")),
            DispatchTarget::ByName(Arc::from("ac")),
        ]);
        actor.collect_and_solve(&equipment, &mut solver).unwrap();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 2, "both units keep their pending dispatch");
        let capacity = |idx: usize| match &requests[idx].signal {
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                assert!(!*degraded);
                *capacity_w
            }
            other => panic!("expected IdealCapacity, got {other:?}"),
        };
        assert_eq!(
            capacity(0),
            0.0,
            "the furnace's heating root is proven non-delivering and dispatched as zero"
        );
        assert_eq!(
            capacity(1).to_bits(),
            expected_ac.to_bits(),
            "the air conditioner's delivering cooling root must be unchanged bitwise"
        );
        assert_eq!(requests[0].priority, PriorityTier::Schedule);
        assert_eq!(requests[1].priority, PriorityTier::Schedule);
        #[cfg(feature = "profiling")]
        {
            let counters = solver.ideal_capacity_counters();
            assert_eq!(counters.roots_skipped, 1);
            assert_eq!(counters.roots_solved, 1);
            assert_eq!(counters.free_float_projections, 1);
        }
    }

    #[test]
    fn legacy_single_indoor_zone_keeps_scalar_solves_across_auxiliary_zones() {
        let mut env = multi_zone_env();
        env.zones.push(hares_types::ZoneState {
            id: ZoneId(2),
            temperature_c: 26.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        let mut solver = two_zone_solver(&env, false);
        let ports = PortSlots {
            thermal: vec![
                hares_types::ThermalAccumulator::new(ZoneId(1)),
                hares_types::ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let mut scalar_reference = solver.clone();
        let expected = [
            scalar_reference.solve_ideal_capacity_for_target(ZoneId(1), 21.0),
            scalar_reference.solve_ideal_capacity_for_target(ZoneId(2), 23.0),
        ];
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(MockIdealEquipment::new("a", Some((ZoneId(1), 21.0)), None)),
            Box::new(MockIdealEquipment::new("b", Some((ZoneId(2), 23.0)), None)),
        ];
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(vec![
            DispatchTarget::ByName(Arc::from("a")),
            DispatchTarget::ByName(Arc::from("b")),
        ]);
        actor.collect_and_solve(&equipment, &mut solver).unwrap();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 2);
        for (request, expected) in requests.iter().zip(expected) {
            match &request.signal {
                ControlSignal::IdealCapacity { capacity_w, .. } => assert!(
                    (capacity_w - expected).abs() < 1e-9,
                    "legacy scalar capacity changed: joint={capacity_w}, scalar={expected}"
                ),
                other => panic!("expected IdealCapacity, got {other:?}"),
            }
        }
    }

    #[test]
    fn multi_zone_sequential_capacity_reuses_the_joint_result() {
        let mut env = multi_zone_env();
        env.zones.push(hares_types::ZoneState {
            id: ZoneId(2),
            temperature_c: 26.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        let mut solver = two_zone_solver(&env, true);
        let ports = PortSlots {
            thermal: vec![
                hares_types::ThermalAccumulator::new(ZoneId(1)),
                hares_types::ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(MockIdealEquipment::new("a", Some((ZoneId(1), 21.0)), None)),
            Box::new(MockIdealEquipment::new("b", Some((ZoneId(2), 23.0)), None)),
        ];
        let mut actor = SolverFeedbackActor::new();
        let err = actor
            .capacity_for_sequential_target(&mut solver, ZoneId(1), 21.0)
            .expect_err("a missing joint result must not become a zero-capacity request");
        assert!(err.to_string().contains("returned no capacity"));
        actor.collect_and_solve(&equipment, &mut solver).unwrap();
        let expected = actor.solved_capacities.clone();
        assert_eq!(expected.len(), 2);
        for (zone, target_c) in [(ZoneId(1), 21.0), (ZoneId(2), 23.0)] {
            let actual = actor
                .capacity_for_sequential_target(&mut solver, zone, target_c)
                .unwrap();
            let expected = expected
                .iter()
                .find(|(expected_zone, _)| *expected_zone == zone)
                .map(|(_, capacity)| *capacity)
                .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn collect_and_solve_rejects_conflicting_same_zone_targets_fail_closed() {
        let env = multi_zone_env();
        let mut solver = multi_zone_solver(&env);
        let ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(MockIdealEquipment::new("a", Some((ZoneId(1), 20.0)), None)),
            Box::new(MockIdealEquipment::new("b", Some((ZoneId(1), 22.0)), None)),
        ];
        let mut actor = SolverFeedbackActor::new();
        let err = actor
            .collect_and_solve(&equipment, &mut solver)
            .expect_err("conflicting same-zone target temperatures must fail closed");
        assert!(
            err.to_string()
                .contains("conflicting ideal-capacity targets"),
            "unexpected error: {err}"
        );
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "a failed solve must not dispatch a plausible capacity: {requests:?}"
        );
    }

    #[test]
    fn collect_and_solve_deduplicates_identical_targets_and_scales_each_unit() {
        let env = multi_zone_env();
        let mut solver = multi_zone_solver(&env);
        let ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(MockIdealEquipment::new("a", Some((ZoneId(1), 21.0)), None)),
            Box::new(MockIdealEquipment::new("b", Some((ZoneId(1), 21.0)), None)),
        ];
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(vec![
            DispatchTarget::ByName(Arc::from("a")),
            DispatchTarget::ByName(Arc::from("b")),
        ]);
        actor.set_sequential_delivery_scales(vec![
            crate::dwelling::sequential_hvac::SequentialDeliveryScales {
                heating: 1.0,
                cooling: 1.0,
            },
            crate::dwelling::sequential_hvac::SequentialDeliveryScales {
                heating: 0.4,
                cooling: 1.0,
            },
        ]);
        actor.collect_and_solve(&equipment, &mut solver).unwrap();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 2);
        let capacity = |idx: usize| match &requests[idx].signal {
            ControlSignal::IdealCapacity { capacity_w, .. } => *capacity_w,
            other => panic!("expected IdealCapacity, got {other:?}"),
        };
        let first = capacity(0);
        let second = capacity(1);
        assert!(first.abs() > 1.0);
        assert!(
            (second - first * 0.4).abs() < 1e-9,
            "deduplicated identical targets must still scale each unit's share: first={first}, second={second}"
        );
    }

    #[test]
    fn single_zone_and_multi_zone_branches_choose_the_same_band_bound_by_capacity_sign() {
        for (temp_c, expected_target_c, expect_cooling) in [(26.0, 25.0, true), (18.0, 21.0, false)]
        {
            for multi_zone in [false, true] {
                let mut env = multi_zone_env();
                env.zones[0].temperature_c = temp_c;
                env.zones.push(hares_types::ZoneState {
                    id: ZoneId(2),
                    temperature_c: temp_c,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                });
                let mut solver = two_zone_solver(&env, multi_zone);
                let ports = PortSlots {
                    thermal: vec![
                        hares_types::ThermalAccumulator::new(ZoneId(1)),
                        hares_types::ThermalAccumulator::new(ZoneId(2)),
                    ],
                    ..Default::default()
                };
                solver.prepare_inputs(&ports, &env).unwrap();
                let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(MockIdealEquipment::new(
                    "band",
                    None,
                    Some((ZoneId(1), 21.0, 25.0)),
                ))];
                let mut actor = SolverFeedbackActor::new();
                actor.collect_and_solve(&equipment, &mut solver).unwrap();
                assert_eq!(actor.pending.len(), 1);
                let entry = actor.pending[0];
                assert_eq!(entry.equipment_index, 0);
                let target_c = entry.target_c;
                let capacity_w = entry.capacity_w;
                let degraded = entry.degraded;
                assert_eq!(
                    target_c, expected_target_c,
                    "multi_zone={multi_zone}, temp={temp_c}"
                );
                assert!(!degraded);
                if expect_cooling {
                    assert!(
                        capacity_w < 0.0,
                        "expected cooling capacity, multi_zone={multi_zone}, temp={temp_c}, \
                         got {capacity_w}"
                    );
                } else {
                    assert!(
                        capacity_w > 0.0,
                        "expected heating capacity, multi_zone={multi_zone}, temp={temp_c}, \
                         got {capacity_w}"
                    );
                }
            }
        }
    }

    fn two_zone_env() -> EnvironmentState {
        let mut env = multi_zone_env();
        env.zones.push(hares_types::ZoneState {
            id: ZoneId(2),
            temperature_c: 20.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        env
    }

    fn prepare_two_zone_solver(solver: &mut ThermalSolver, env: &EnvironmentState) {
        let ports = PortSlots {
            thermal: vec![
                hares_types::ThermalAccumulator::new(ZoneId(1)),
                hares_types::ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, env).unwrap();
    }

    #[test]
    fn multi_target_delivery_preview_receives_the_joint_solved_zone_slice() {
        let env = multi_zone_env();
        let targets = vec![
            IdealTarget {
                zone: ZoneId(1),
                target_c: 21.0,
                axis: ThermostatAxis::Heating,
            },
            IdealTarget {
                zone: ZoneId(2),
                target_c: 25.0,
                axis: ThermostatAxis::Cooling,
            },
        ];
        let expected = vec![(ZoneId(1), 21.0, 900.0), (ZoneId(2), 25.0, -600.0)];
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(
            MockIdealEquipment::multi_target_with_expected("MSHP", targets, expected),
        )];
        let mut actor = SolverFeedbackActor::new();
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 0,
            zone: Some(ZoneId(1)),
            target_c: 21.0,
            capacity_w: 900.0,
            degraded: false,
        });
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 0,
            zone: Some(ZoneId(2)),
            target_c: 25.0,
            capacity_w: -600.0,
            degraded: false,
        });
        assert!(
            actor.any_indoor_hvac_will_deliver(&equipment, &env, &[true]),
            "the multi-target preview must receive both zones' solved capacities together"
        );
    }

    #[test]
    fn multi_target_delivery_preview_uses_capacities_from_the_joint_collect_solve() {
        let env = two_zone_env();
        let mut solver = two_zone_solver(&env, true);
        prepare_two_zone_solver(&mut solver, &env);
        let targets = vec![
            IdealTarget {
                zone: ZoneId(1),
                target_c: 21.0,
                axis: ThermostatAxis::Heating,
            },
            IdealTarget {
                zone: ZoneId(2),
                target_c: 19.0,
                axis: ThermostatAxis::Cooling,
            },
        ];
        let requests = vec![
            IdealCapacityRequest {
                zone: ZoneId(1),
                target: IdealCapacityTarget::Heating(21.0),
            },
            IdealCapacityRequest {
                zone: ZoneId(2),
                target: IdealCapacityTarget::Cooling(19.0),
            },
        ];
        let mut reference = solver.clone();
        let mut solved = Vec::new();
        reference
            .solve_ideal_capacities_for_targets(&requests, &mut solved)
            .expect("the reference joint solve succeeds");
        assert_eq!(solved.len(), 2);
        let expected: Vec<(ZoneId, f64, f64)> = targets
            .iter()
            .map(|target| {
                let capacity = solved
                    .iter()
                    .find(|(zone, _)| *zone == target.zone)
                    .map(|(_, capacity)| *capacity)
                    .expect("the joint solve returns every requested zone");
                match target.axis {
                    ThermostatAxis::Heating => {
                        assert!(
                            capacity > 1.0,
                            "heating solved capacity must be positive: {capacity}"
                        );
                    }
                    ThermostatAxis::Cooling => {
                        assert!(
                            capacity < -1.0,
                            "cooling solved capacity must be negative: {capacity}"
                        );
                    }
                }
                (target.zone, target.target_c, capacity)
            })
            .collect();
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(
            MockIdealEquipment::multi_target_with_expected("MSHP", targets, expected),
        )];
        let mut actor = SolverFeedbackActor::new();
        actor
            .collect_ideal_capacities_only(&equipment, &mut solver)
            .expect("the joint collect solve succeeds");
        assert_eq!(actor.pending.len(), 2);
        assert!(
            actor.any_indoor_hvac_will_deliver(&equipment, &env, &[true]),
            "the preview must carry the capacities from the joint collect solve"
        );
    }

    #[test]
    fn delivery_preview_handles_mixed_scalar_and_multi_target_equipment() {
        let env = two_zone_env();
        let make_equipment = || -> Vec<Box<dyn Equipment>> {
            let targets = vec![
                IdealTarget {
                    zone: ZoneId(1),
                    target_c: 21.0,
                    axis: ThermostatAxis::Heating,
                },
                IdealTarget {
                    zone: ZoneId(2),
                    target_c: 25.0,
                    axis: ThermostatAxis::Cooling,
                },
            ];
            let expected = vec![(ZoneId(1), 21.0, 900.0), (ZoneId(2), 25.0, -600.0)];
            vec![
                Box::new(MockIdealEquipment::new(
                    "Scalar",
                    Some((ZoneId(1), 20.0)),
                    None,
                )),
                Box::new(MockIdealEquipment::multi_target_with_expected(
                    "MSHP", targets, expected,
                )),
            ]
        };
        let pending_scalar = PendingIdealCapacity {
            equipment_index: 0,
            zone: None,
            target_c: 20.0,
            capacity_w: 500.0,
            degraded: false,
        };
        let pending_multi_heat = PendingIdealCapacity {
            equipment_index: 1,
            zone: Some(ZoneId(1)),
            target_c: 21.0,
            capacity_w: 900.0,
            degraded: false,
        };
        let pending_multi_cool = PendingIdealCapacity {
            equipment_index: 1,
            zone: Some(ZoneId(2)),
            target_c: 25.0,
            capacity_w: -600.0,
            degraded: false,
        };
        for scalar_first in [false, true] {
            let equipment = make_equipment();
            let mut actor = SolverFeedbackActor::new();
            if scalar_first {
                actor.push_pending(pending_scalar);
                actor.push_pending(pending_multi_heat);
                actor.push_pending(pending_multi_cool);
            } else {
                actor.push_pending(pending_multi_heat);
                actor.push_pending(pending_multi_cool);
                actor.push_pending(pending_scalar);
            }
            assert!(
                actor.any_indoor_hvac_will_deliver(&equipment, &env, &[true, true]),
                "scalar_first={scalar_first}: mixed scalar and multi-target previews must both deliver"
            );
            assert!(
                actor.any_indoor_hvac_will_deliver(&equipment, &env, &[true, false]),
                "scalar_first={scalar_first}: the scalar unit's delivery must be visible"
            );
            assert!(
                actor.any_indoor_hvac_will_deliver(&equipment, &env, &[false, true]),
                "scalar_first={scalar_first}: the multi-target unit's delivery must be visible"
            );
        }
    }

    #[test]
    fn multi_target_equipment_dispatches_zone_scoped_capacity_per_zone() {
        let env = two_zone_env();
        let mut solver = two_zone_solver(&env, true);
        prepare_two_zone_solver(&mut solver, &env);
        let targets = vec![
            IdealTarget {
                zone: ZoneId(1),
                target_c: 21.0,
                axis: ThermostatAxis::Heating,
            },
            IdealTarget {
                zone: ZoneId(2),
                target_c: 22.0,
                axis: ThermostatAxis::Heating,
            },
        ];
        let equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(MockIdealEquipment::multi_target("MSHP", targets))];
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(vec![DispatchTarget::ByName(Arc::from("MSHP"))]);
        actor
            .collect_and_solve(&equipment, &mut solver)
            .expect("the multi-zone joint solve succeeds");
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(
            requests.len(),
            2,
            "one zone-scoped signal per calling head: {requests:?}"
        );
        let mut zones = Vec::new();
        for request in &requests {
            assert_eq!(request.priority, PriorityTier::Schedule);
            match &request.signal {
                ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone,
                    capacity_w,
                    degraded,
                }) => {
                    assert!(capacity_w.is_finite() && *capacity_w > 1.0);
                    assert!(!degraded);
                    zones.push(*zone);
                }
                other => panic!("expected IdealCapacityForZone, got {other:?}"),
            }
        }
        zones.sort_by_key(|zone| zone.0);
        assert_eq!(zones, vec![ZoneId(1), ZoneId(2)]);
        assert!(
            !requests
                .iter()
                .any(|request| matches!(request.signal, ControlSignal::IdealCapacity { .. })),
            "multi-target equipment must not emit the unscoped legacy signal"
        );
    }

    #[test]
    fn multi_target_equipment_fails_closed_on_a_single_zone_solver() {
        let env = two_zone_env();
        let mut solver = two_zone_solver(&env, false);
        let targets = vec![
            IdealTarget {
                zone: ZoneId(1),
                target_c: 21.0,
                axis: ThermostatAxis::Heating,
            },
            IdealTarget {
                zone: ZoneId(2),
                target_c: 22.0,
                axis: ThermostatAxis::Heating,
            },
        ];
        let equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(MockIdealEquipment::multi_target("MSHP", targets))];
        let mut actor = SolverFeedbackActor::new();
        let err = actor
            .collect_and_solve(&equipment, &mut solver)
            .expect_err("a single-zone solver cannot resolve multi-head targets");
        assert!(matches!(err, HaresError::Control(_)));
        let message = err.to_string();
        assert!(
            message.contains("multi-zone") && message.contains("MSHP"),
            "the failure names the solver requirement and the equipment: {message}"
        );
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert!(requests.is_empty(), "a failed solve dispatches nothing");
    }

    #[test]
    fn multi_target_equipment_fails_closed_when_the_solve_omits_a_calling_zone() {
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(MockIdealEquipment::multi_target(
            "MSHP",
            vec![IdealTarget {
                zone: ZoneId(2),
                target_c: 22.0,
                axis: ThermostatAxis::Heating,
            }],
        ))];
        let actor = SolverFeedbackActor::new();
        let request = IdealCapacityRequest {
            zone: ZoneId(2),
            target: IdealCapacityTarget::Heating(22.0),
        };

        let err = actor
            .solved_capacity_for_request(&equipment, 0, &request)
            .expect_err("an omitted zone must not become a zero-capacity dispatch");
        assert!(matches!(err, HaresError::Control(_)));
        assert!(
            err.to_string().contains("zone 2")
                && err.to_string().contains("multi-target equipment 'MSHP'"),
            "the failure names the omitted zone and equipment: {err}"
        );
    }

    #[test]
    fn multi_target_equipment_rejects_a_non_identity_sequential_scale() {
        let env = two_zone_env();
        let mut solver = two_zone_solver(&env, true);
        prepare_two_zone_solver(&mut solver, &env);
        let targets = vec![IdealTarget {
            zone: ZoneId(1),
            target_c: 21.0,
            axis: ThermostatAxis::Heating,
        }];
        let equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(MockIdealEquipment::multi_target("MSHP", targets))];
        let mut actor = SolverFeedbackActor::new();
        actor.set_sequential_delivery_scales(vec![
            crate::dwelling::sequential_hvac::SequentialDeliveryScales {
                heating: 0.5,
                cooling: 1.0,
            },
        ]);
        let err = actor
            .collect_and_solve(&equipment, &mut solver)
            .expect_err("multi-target equipment must keep the identity sequential scale");
        assert!(matches!(err, HaresError::Control(_)));
        assert!(
            err.to_string()
                .contains("non-identity sequential delivery scale")
                && err.to_string().contains("MSHP"),
            "the failure names the scale defect and equipment: {err}"
        );
    }

    #[test]
    fn forced_heating_with_zero_solved_capacity_reports_delivery() {
        use hares_equipment::{
            ElectricBaseboardConfig, EquipmentConfig, EquipmentRegistry, HvacSetpointConfig,
        };
        use hares_types::ControlSignal;

        let env = multi_zone_env();
        let cfg = EquipmentConfig::from_typed(
            "Baseboard".to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                equipment_id: None,
                zone_id: Some(1),
                capacity_w: 3_000.0,
                eir: 1.0,
                fraction_load_served: None,
                setpoint: HvacSetpointConfig::default(),
            },
        )
        .expect("typed baseboard config");
        let mut unit = EquipmentRegistry::new()
            .create("Electric Baseboard", cfg.clone())
            .expect("baseboard created");
        unit.init(&cfg, &env).expect("baseboard initializes");
        unit.prepare_control(&env);
        unit.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .expect("mode override accepted");
        unit.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .expect("ideal request accepted");
        let _ = unit.update_control(&env);

        let equipment: Vec<Box<dyn Equipment>> = vec![unit];
        let mut actor = SolverFeedbackActor::new();
        actor.push_pending(PendingIdealCapacity {
            equipment_index: 0,
            zone: None,
            target_c: 21.0,
            capacity_w: 0.0,
            degraded: false,
        });
        assert!(
            actor.any_indoor_hvac_will_deliver(&equipment, &env, &[true]),
            "forced heating delivers its full-duty fallback at zero solved capacity, so the \
             delivery interlock and telemetry must agree"
        );
    }
}
