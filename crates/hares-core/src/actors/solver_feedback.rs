//! SolverFeedbackActor: bridges thermal solver to IdealHvac equipment.
//!
//! Collects ideal capacity targets from equipment (via `ideal_target()` or
//! `ideal_band_targets()`), calls the solver to back-compute the required
//! capacity, and dispatches
//! `IdealCapacity` signals through the standard Actor::decide() interface.
//!
//! It also dispatches each zone's non-HVAC share of the sensible input
//! column (the solver's last-integrate split) to the zone's cycling
//! equipment, so the band-position duty estimate nets the same share out
//! of its delivery that the ideal solve nets out of its capacity.
//!
//! Uses equipment indices internally and pre-cached `DispatchTarget`s
//! (set once via `set_dispatch_targets()`) to minimize per-step work.
//! `decide()` clones cached `DispatchTarget`s (cheap Arc refcount bump).

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_envelope::ThermalSolver;
use hares_equipment::Equipment;
use hares_types::{ControlSignal, EnvironmentState, TelemetryField, ZoneId};

use crate::Actor;
use crate::dwelling::sequential_hvac::SequentialDeliveryScales;

/// Actor that bridges thermal solver back-solve to IdealHvac equipment.
///
/// Stored as a typed field on `Dwelling` (not in the generic `actors` Vec)
/// so the dwelling can call `collect_and_solve()` with typed access before
/// the actor decision phase.
pub struct SolverFeedbackActor {
    /// Pre-allocated buffer for pending ideal capacity dispatches.
    /// Each entry is (equipment_index, target_c, capacity_w, degraded).
    pending: Vec<(usize, f64, f64, bool)>,
    /// Pre-allocated buffer for pending non-HVAC share dispatches.
    /// Each entry is (equipment_index, zone, non_hvac_input_w).
    pending_shares: Vec<(usize, ZoneId, f64)>,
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
}

impl SolverFeedbackActor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4),
            pending_shares: Vec::with_capacity(8),
            dispatch_targets: Vec::new(),
            sequential_delivery_scales: Vec::new(),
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
    ) {
        self.collect_ideal_capacities_only(equipment, solver);
        self.collect_shares(equipment, solver);
    }

    /// Re-solve only the ideal-capacity targets, leaving the pending
    /// non-HVAC share signals untouched.
    ///
    /// The step pipeline's rare post-Step-2a actor-override reconciliation
    /// calls this to re-size the ideal solve under the corrected window
    /// state, then dispatches through [`Self::decide_ideal_capacities_only`].
    /// The shares were already dispatched in the step's main pass and must
    /// not be re-emitted.
    pub fn collect_ideal_capacities_only(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        solver: &mut ThermalSolver,
    ) {
        self.pending.clear();
        for (idx, eq) in equipment.iter().enumerate() {
            let resolved = if let Some((zone, heating_c, cooling_c)) = eq.ideal_band_targets() {
                // Dual-bound comfort band: try the heating bound first. A
                // positive solve lands the zone at heating_c; otherwise solve
                // the cooling bound through the cached shared prefix and
                // Woodbury factorization, and deliver its negative capacity
                // only when the uncontrolled step would cross cooling_c. An
                // in-band release resolves to zero delivery on the heating
                // bound.
                let q_heat = solver.solve_ideal_capacity_for_target(zone, heating_c);
                if q_heat > 0.0 {
                    Some((heating_c, q_heat, zone))
                } else {
                    let q_cool = solver.solve_ideal_capacity_for_target(zone, cooling_c);
                    if q_cool < 0.0 {
                        Some((cooling_c, q_cool, zone))
                    } else {
                        Some((heating_c, 0.0, zone))
                    }
                }
            } else {
                eq.ideal_target().map(|(zone, target_c)| {
                    let solved_capacity_w = solver.solve_ideal_capacity_for_target(zone, target_c);
                    (target_c, solved_capacity_w, zone)
                })
            };
            if let Some((target_c, solved_capacity_w, zone)) = resolved {
                // A sequential group member is evaluated against its own
                // active-axis share of the real load, not the whole solved
                // load or its share on the other axis. The signed solve
                // selects the only axis whose equipment direction can deliver;
                // an in-band no-call solve remains suppressed by the
                // equipment's target-direction predicate.
                let scale = self
                    .sequential_delivery_scales
                    .get(idx)
                    .copied()
                    .map_or(1.0, |scales| scales.for_solved_capacity(solved_capacity_w));
                let capacity_w = solved_capacity_w * scale;
                let degraded = solver.zone_capacity_degraded(zone);
                self.pending.push((idx, target_c, capacity_w, degraded));
            }
        }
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
        self.pending.iter().any(|&(idx, target_c, capacity_w, _)| {
            is_indoor_hvac.get(idx).copied().unwrap_or(false)
                && equipment[idx].ideal_capacity_has_delivery(env, target_c, capacity_w)
        })
    }

    /// Queue only the pending ideal-capacity signals, leaving the pending
    /// non-HVAC shares for a later [`Actor::decide`] pass. Used by the
    /// pipeline's reconciliation path, which already dispatched the shares.
    pub fn decide_ideal_capacities_only(&mut self, out: &mut Vec<DispatchRequest>) {
        for (idx, _target_c, capacity_w, degraded) in self.pending.drain(..) {
            let Some(target) = self.dispatch_targets.get(idx) else {
                tracing::warn!(
                    idx,
                    len = self.dispatch_targets.len(),
                    "dispatch_targets not synced with equipment"
                );
                continue;
            };
            out.push(DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::IdealCapacity {
                    capacity_w,
                    degraded,
                },
                priority: PriorityTier::Schedule,
            });
        }
    }

    /// Collect the per-zone non-HVAC shares for every cycling-class
    /// thermostat equipment.
    ///
    /// Each cycling unit receives every zone's share and keeps only its own
    /// served zone's at apply time. The ideal controllers hold their
    /// setpoints through the solver's own netted dispatch and the tank
    /// thermostats are not zone-air equipment, so neither consumes the
    /// share. The signals queue with the step's other actor signals and
    /// apply before the dispatch pass's `update_control` re-run, so the
    /// cycling duty sees the same share the ideal solve used.
    pub fn collect_shares(&mut self, equipment: &[Box<dyn Equipment>], solver: &ThermalSolver) {
        self.pending_shares.clear();
        let shares = solver.non_hvac_zone_inputs();
        if shares.is_empty() {
            return;
        }
        for (idx, eq) in equipment.iter().enumerate() {
            if eq.thermostat_band_class() != Some(hares_types::ThermostatBandClass::Cycling) {
                continue;
            }
            for (&zone, &watts) in shares {
                self.pending_shares.push((idx, zone, watts));
            }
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
        self.pending
            .push((equipment_index, 20.0, capacity_w, degraded));
    }

    #[cfg(test)]
    fn collect_with(
        &mut self,
        equipment: &[Box<dyn Equipment>],
        mut solve: impl FnMut(hares_types::ZoneId, f64) -> f64,
    ) {
        self.pending.clear();
        for (idx, eq) in equipment.iter().enumerate() {
            if let Some((zone, target_c)) = eq.ideal_target() {
                let capacity_w = solve(zone, target_c);
                self.pending.push((idx, target_c, capacity_w, false));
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
        for (idx, zone, watts) in self.pending_shares.drain(..) {
            let Some(target) = self.dispatch_targets.get(idx) else {
                tracing::warn!(
                    idx,
                    len = self.dispatch_targets.len(),
                    "dispatch_targets not synced with equipment"
                );
                continue;
            };
            out.push(DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::NonHvacZoneInput { zone, watts },
                priority: PriorityTier::Schedule,
            });
        }
        for (idx, _target_c, capacity_w, degraded) in self.pending.drain(..) {
            let Some(target) = self.dispatch_targets.get(idx) else {
                tracing::warn!(
                    idx,
                    len = self.dispatch_targets.len(),
                    "dispatch_targets not synced with equipment"
                );
                continue;
            };
            // `Schedule` tier — matches the central `From<&ControlSignal>
            // for PriorityTier` mapping. Solver feedback operates at the
            // normal schedule level; user overrides and grid DR signals
            // take precedence over solver-computed ideal capacity.
            out.push(DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::IdealCapacity {
                    capacity_w,
                    degraded,
                },
                priority: PriorityTier::Schedule,
            });
        }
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
        actor.pending.push((0, 20.0, 5000.0, false));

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
        actor.pending.push((0, 20.0, 5000.0, false));
        actor.pending.push((1, 26.0, -3000.0, false));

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
}
