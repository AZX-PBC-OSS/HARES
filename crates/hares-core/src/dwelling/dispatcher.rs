//! The control dispatcher: the tier queues, the cross-pass priority
//! ledger, the routing that applies queued signals to equipment, and the
//! end-use addressing vocabulary the target-conflict checks share with
//! the roster's own target accounting.

use std::collections::VecDeque;
use std::sync::Arc;

#[cfg(feature = "observe")]
use hares_control::PriorityTier;
use hares_control::{DispatchRequest, DispatchTarget, PRIORITY_TIER_COUNT};
use hares_equipment::{ControlGateOutcome, Equipment, PreparedControlSignal};
use hares_types::{ControlSignal, EndUse, HaresError, ThermostatAxis, ZoneId};

use super::warnings::WarningLog;
use crate::health::RejectionGate;
#[cfg(feature = "observe")]
use crate::observer::{DispatchedSignal, SameTierConflict};

/// One step's queued-request bound: the construction-time capacity the
/// actor dispatch buffer and each priority tier's queue pre-size for.
/// An event's requests (the EV driver's arrival, the BMS's
/// re-evaluation) queue inside the bound, so a steady-state event pays
/// no first-growth fill; `clear` and `drain` keep the capacity, so the
/// fills are once per buffer, per process.
pub(super) const ACTOR_DISPATCH_BOUND: usize = 16;

/// Internal control queue and routing logic.
///
/// # Tier ordering (across priority levels)
///
/// Signals are bucketed into tier queues on `queue()` and drained low→high in
/// `dispatch_into()`. Because every signal fires (no deduplication), the
/// highest-priority tier writes last and wins. Equipment `apply_control` must
/// be overwrite-safe (idempotent set, not accumulate).
///
/// # Same-tier conflict resolution
///
/// Within a single priority tier, signals are dispatched in FIFO order (the
/// order they were queued). When two or more signals at the same tier target
/// the same equipment, the last signal queued within that tier wins because
/// `apply_control` is overwrite-safe — each subsequent `apply_control` call
/// overwrites the state written by the prior call for the same target. There
/// is no deduplication, merging, or composition within a tier.
///
/// **Strategy:** last-write-wins (FIFO queuing order within the tier).
///
/// **Rationale:** Simple, deterministic for a given actor registration order,
/// and requires no per-signal-type composition rules. Composition strategies
/// — most-restrictive (min consumption for curtailment, widest deadband for
/// thermostats), least-restrictive, weighted average — would require
/// signal-type-specific merge logic that must be designed and maintained for
/// every new signal variant. Last-write-wins avoids this complexity while
/// remaining predictable: the outcome is fully determined by the order in
/// which actors emit signals into the same tier.
///
/// **Implications:**
/// - Simulation results depend on actor registration order. Reordering actor
///   registration — e.g. swapping the order in which two DR programs are
///   added — changes which signal wins when both target the same equipment
///   at the same tier.
/// - Reproducibility requires recording actor registration order alongside
///   simulation outputs. The debug/invariant-check log emitted at dwelling
///   initialization captures this order explicitly.
/// - Upstream callers that programmatically register actors must be aware
///   that the last-added actor at a given tier dominates for shared targets.
///
/// # Cross-dispatch ledger
///
/// A single timestep may dispatch multiple times (e.g. once pre-thermal-FSM to
/// flush externally queued setpoints, once post-actor-decide to apply actor
/// signals). `begin_step()` resets the cross-dispatch conflict ledger so that
/// priority ordering holds across passes: a lower-priority signal arriving
/// in a later pass is SKIPPED when a higher-priority signal has already been
/// applied to the same target in an earlier pass. Zone-scoped requests are
/// tracked by equipment and head zone, so an override on one head does not
/// suppress another head's control.
pub(super) struct ControlDispatcher {
    by_tier: [VecDeque<DispatchRequest>; PRIORITY_TIER_COUNT],
    /// Scratch buffer for conflict detection -- tracks (target, zone, tier_index).
    /// Pre-allocated, cleared at the start of each step via `begin_step()`.
    /// Preserved across multiple dispatch passes within a single step so that
    /// priority inversion cannot occur: once a tier has been seen for a target
    /// and head zone, strictly lower tiers are rejected even if queued later.
    seen_targets: Vec<(DispatchTarget, Option<ZoneId>, usize)>,
    /// The observing conflict scan's own per-pass throwaway: the passes
    /// whose conflicts the merged capture does not keep (the
    /// post-decide pass's and the derived passes', by the merge's own
    /// contract) record into this scratch. Cleared per pass, so the
    /// steady state reuses its capacity.
    #[cfg(feature = "observe")]
    conflict_scratch: Vec<SameTierConflict>,
    /// The observing conflict scan's rented inner signals buffers: a
    /// record rents its `signals` Vec from here and the cleared
    /// records' buffers return to the pool, so the steady state
    /// allocates none.
    #[cfg(feature = "observe")]
    conflict_signal_pool: Vec<Vec<ControlSignal>>,
    /// The observing conflict scan's recorded-from ledger: the indexes
    /// whose conflict groups are already recorded, cleared per tier
    /// scan, so the steady state reuses its capacity.
    #[cfg(feature = "observe")]
    recorded_from_scratch: Vec<usize>,
}

/// Returns true if two dispatch targets route to the same physical equipment,
/// accounting for `ByEndUse` expansion against the equipment list.
///
/// Unlike `DispatchTarget::conflicts_with()`, this resolves `ByEndUse` targets
/// to the equipment names they match, so cross-variant pairs (e.g.
/// `ByEndUse(BATTERY)` vs `ByName("Battery #1")`) are correctly detected as
/// conflicting when they target the same physical equipment.
///
/// Used by the same-tier conflict pre-scans in `dispatch_into_observed`,
/// which operate on raw
/// pre-expansion queue entries where cross-variant calls are expected.
#[cfg(feature = "observe")]
fn targets_conflict(
    a: &DispatchRequest,
    b: &DispatchRequest,
    equipment: &[Box<dyn Equipment>],
) -> bool {
    match (&a.target, &b.target) {
        (DispatchTarget::ByName(an), DispatchTarget::ByName(bn)) => {
            an == bn && zone_scoped_signals_conflict(&a.signal, &b.signal)
        }
        (DispatchTarget::ByEndUse(ae), DispatchTarget::ByEndUse(be)) => {
            ae == be && zone_scoped_signals_conflict(&a.signal, &b.signal)
        }
        (DispatchTarget::ByName(name), DispatchTarget::ByEndUse(end_use)) => {
            named_unit_addressed_by_end_use(equipment, name, end_use, &b.signal, &a.signal)
        }
        (DispatchTarget::ByEndUse(end_use), DispatchTarget::ByName(name)) => {
            named_unit_addressed_by_end_use(equipment, name, end_use, &a.signal, &b.signal)
        }
    }
}

#[cfg(feature = "observe")]
fn named_unit_addressed_by_end_use(
    equipment: &[Box<dyn Equipment>],
    name: &str,
    end_use: &EndUse,
    end_use_signal: &ControlSignal,
    named_signal: &ControlSignal,
) -> bool {
    if !zone_scoped_signals_conflict(named_signal, end_use_signal) {
        return false;
    }
    let reach = EndUseReach::of(end_use_signal);
    equipment.iter().any(|eq| {
        eq.descriptor().name.as_str() == name
            && addressed_by_end_use(&**eq, end_use, reach)
            && zone_scoped_signal_matches(&**eq, end_use_signal)
    })
}

impl Default for ControlDispatcher {
    fn default() -> Self {
        Self {
            // Each tier's queue pre-sizes at construction for one step's
            // queued-request bound, the same bound the actor dispatch
            // buffer's capacity carries: an event's requests (the EV
            // driver's arrival, the BMS's re-evaluation) queue inside
            // it, so a steady-state event never pays the queue's first
            // growth. `drain` keeps the capacity, so the fill is once
            // per queue, per process.
            by_tier: std::array::from_fn(|_| VecDeque::with_capacity(ACTOR_DISPATCH_BOUND)),
            seen_targets: Vec::with_capacity(16),
            #[cfg(feature = "observe")]
            conflict_scratch: Vec::new(),
            #[cfg(feature = "observe")]
            conflict_signal_pool: Vec::new(),
            #[cfg(feature = "observe")]
            recorded_from_scratch: Vec::new(),
        }
    }
}

impl ControlDispatcher {
    pub(super) fn queue(&mut self, request: DispatchRequest) {
        self.by_tier[request.priority.index()].push_back(request);
    }

    /// The queued requests in dispatch order: tier queues ascending, FIFO
    /// within each tier. The checkpoint's runtime sidecar carries this so a
    /// restored home re-dispatches exactly the requests the saved run held.
    pub(super) fn pending_requests(&self) -> Vec<DispatchRequest> {
        self.by_tier
            .iter()
            .flat_map(|tier| tier.iter().cloned())
            .collect()
    }

    /// The queued requests bucketed by priority tier, in dispatch order:
    /// tier queues ascending, FIFO within each tier. A prepared restore's
    /// Phase 1 calls this so Phase 2 installs the queues with a move.
    pub(super) fn bucket_pending(
        requests: Vec<DispatchRequest>,
    ) -> [VecDeque<DispatchRequest>; PRIORITY_TIER_COUNT] {
        let mut by_tier: [VecDeque<DispatchRequest>; PRIORITY_TIER_COUNT] =
            std::array::from_fn(|_| VecDeque::with_capacity(ACTOR_DISPATCH_BOUND));
        for request in requests {
            by_tier[request.priority.index()].push_back(request);
        }
        by_tier
    }

    /// Replaces the tier queues with `by_tier` in one move, leaving the
    /// scratch ledgers alone.
    pub(super) fn install_pending_by_tier(
        &mut self,
        by_tier: [VecDeque<DispatchRequest>; PRIORITY_TIER_COUNT],
    ) {
        self.by_tier = by_tier;
    }

    /// Resets the per-step priority ledger. Must be called once per timestep
    /// before the first `dispatch_into` call; subsequent dispatches within the
    /// step inherit the ledger so priority ordering holds across passes.
    pub(super) fn begin_step(&mut self) {
        self.seen_targets.clear();
    }

    pub(super) fn dispatch_into(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
    ) -> Result<u64, HaresError> {
        self.drain_tiers(
            equipment,
            warnings,
            rejected_control_signals,
            |_, _, _, _, _| {},
        )
    }

    /// Drain solver-derived ideal-capacity replacements after the step's
    /// controls have committed. Those replacements are computed from the
    /// committed controls, so an earlier higher-priority setpoint or mode
    /// signal must not suppress its own reconciled capacity.
    pub(super) fn dispatch_ideal_reconciliation_into(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
    ) -> Result<u64, HaresError> {
        // The final solver-derived replacement pass is authoritative: its
        // signals arrive after controls have committed, so priority rejection
        // does not apply. Record the ledger entry for any later pass but skip
        // the conflict scans this pass would never reject on.
        for (tier_idx, tier_que) in self.by_tier.iter_mut().enumerate() {
            for request in tier_que.drain(..) {
                self.seen_targets.push((
                    request.target.clone(),
                    zone_scoped_signal_zone(&request.signal),
                    tier_idx,
                ));
                route_request(&request, equipment, warnings, rejected_control_signals)?;
            }
        }
        Ok(0)
    }

    /// Apply a solver-derived ideal-capacity batch directly without routing
    /// it through the tier queues: the batch is computed from the committed
    /// controls after Step 2, so its Schedule-tier signals are authoritative
    /// replacements. They bypass the cross-pass priority ledger: Schedule is
    /// the lowest tier, so no later pass can be suppressed by them, and any
    /// higher-tier signal in a later pass must still overwrite them.
    pub(super) fn dispatch_ideal_reconciliation_batch(
        &mut self,
        requests: &mut Vec<DispatchRequest>,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
    ) -> Result<u64, HaresError> {
        for request in requests.drain(..) {
            route_request(&request, equipment, warnings, rejected_control_signals)?;
        }
        Ok(0)
    }

    #[cfg(feature = "observe")]
    pub(super) fn dispatch_into_observed_into(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
        signals: &mut Vec<DispatchedSignal>,
        conflicts: Option<&mut Vec<SameTierConflict>>,
    ) -> Result<u64, HaresError> {
        // The pass's conflict scan replaces the passed list's content
        // (`None`: the dispatcher's own scratch, the throwaway whose
        // records the merged capture never keeps); the signals append:
        // the step's merge target (the holder's retained Vec, cleared
        // once per step) concatenates every observing pass's signals in
        // dispatch order, so the captured content is the pre-pass's
        // conflicts plus every pass's signals, exactly what the
        // per-pass-fresh + merge shape produced.
        self.scan_same_tier_conflicts(conflicts, equipment);

        self.drain_tiers(
            equipment,
            warnings,
            rejected_control_signals,
            |request, delivered, overwrote, skipped, non_addressable_count| {
                signals.push(DispatchedSignal {
                    target: request.target.clone(),
                    signal: request.signal.clone(),
                    priority: request.priority,
                    overwrote_earlier: overwrote,
                    delivered: delivered && !skipped,
                    non_addressable_count,
                });
            },
        )
    }

    /// One observing pass's same-tier conflict scan: every tier's
    /// conflicting request groups, recorded once per group with the
    /// group's signals in queue order, into the passed list (or the
    /// dispatcher's own scratch when the caller passes `None`). The
    /// scan's transients are persistent: the records' inner signals
    /// buffers rent from the pool and return from the cleared records,
    /// the recorded-from ledger clears per tier, and the requests are
    /// addressed through the tier's two slices directly, so a
    /// steady-state scan allocates nothing.
    #[cfg(feature = "observe")]
    fn scan_same_tier_conflicts(
        &mut self,
        conflicts: Option<&mut Vec<SameTierConflict>>,
        equipment: &[Box<dyn Equipment>],
    ) {
        let list: &mut Vec<SameTierConflict> = match conflicts {
            Some(list) => list,
            None => &mut self.conflict_scratch,
        };
        // The pass's scan replaces the list's content: the cleared
        // records' inner signals buffers return to the pool, the
        // buffers the next scan's records rent.
        for mut record in list.drain(..) {
            record.signals.clear();
            self.conflict_signal_pool.push(record.signals);
        }
        for (tier_idx, tier_que) in self.by_tier.iter().enumerate() {
            let (head, tail) = tier_que.as_slices();
            let count = head.len() + tail.len();
            // The borrow-free index form: the scan addresses request i
            // through the tier's two slices directly, with no collected
            // Vec of references per tier.
            let request = |i: usize| -> &DispatchRequest {
                if i < head.len() {
                    &head[i]
                } else {
                    &tail[i - head.len()]
                }
            };
            self.recorded_from_scratch.clear();
            for i in 0..count {
                for j in (i + 1)..count {
                    if !targets_conflict(request(i), request(j), equipment) {
                        continue;
                    }
                    let tier = PriorityTier::from_index(tier_idx);
                    let already_recorded = self
                        .recorded_from_scratch
                        .iter()
                        .any(|&k| targets_conflict(request(k), request(i), equipment));
                    if already_recorded {
                        continue;
                    }
                    let mut record_signals = self.conflict_signal_pool.pop().unwrap_or_default();
                    record_signals.clear();
                    record_signals.extend(
                        (0..count)
                            .map(request)
                            .filter(|r| {
                                r.priority == tier && targets_conflict(r, request(i), equipment)
                            })
                            .map(|r| r.signal.clone()),
                    );
                    self.recorded_from_scratch.push(i);
                    list.push(SameTierConflict {
                        tier,
                        target: request(i).target.clone(),
                        signals: record_signals,
                    });
                }
            }
        }
    }

    #[cfg(feature = "observe")]
    pub(super) fn dispatch_ideal_reconciliation_into_observed_into(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
        signals: &mut Vec<DispatchedSignal>,
    ) -> Result<u64, HaresError> {
        self.drain_tiers_with_priority(
            equipment,
            warnings,
            rejected_control_signals,
            false,
            |request, delivered, overwrote, skipped, non_addressable_count| {
                signals.push(DispatchedSignal {
                    target: request.target.clone(),
                    signal: request.signal.clone(),
                    priority: request.priority,
                    overwrote_earlier: overwrote,
                    delivered: delivered && !skipped,
                    non_addressable_count,
                });
            },
        )
    }

    pub(super) fn drain_tiers(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
        on_signal: impl FnMut(&DispatchRequest, bool, bool, bool, u64),
    ) -> Result<u64, HaresError> {
        self.drain_tiers_with_priority(
            equipment,
            warnings,
            rejected_control_signals,
            true,
            on_signal,
        )
    }

    fn drain_tiers_with_priority(
        &mut self,
        equipment: &mut [Box<dyn Equipment>],
        warnings: &mut WarningLog,
        rejected_control_signals: &mut RejectionGate,
        enforce_cross_pass_priority: bool,
        mut on_signal: impl FnMut(&DispatchRequest, bool, bool, bool, u64),
    ) -> Result<u64, HaresError> {
        // NOTE: `seen_targets` is deliberately NOT cleared here. The per-step
        // ledger is reset by `begin_step()` exactly once per timestep so that
        // a lower-priority signal queued after a higher-priority one in an
        // earlier pass does not silently overwrite it.

        let mut total_non_addressable = 0u64;
        for (tier_idx, tier_que) in self.by_tier.iter_mut().enumerate() {
            for request in tier_que.drain(..) {
                match &request.target {
                    DispatchTarget::ByName(_) => {
                        let request_zone = zone_scoped_signal_zone(&request.signal);
                        let prior_higher = enforce_cross_pass_priority
                            && self
                                .seen_targets
                                .iter()
                                .any(|&(ref t, seen_zone, prev_tier)| {
                                    t.conflicts_with(&request.target)
                                        && scoped_zones_conflict(seen_zone, request_zone)
                                        && tier_idx < prev_tier
                                });
                        if prior_higher {
                            tracing::debug!(
                                target_equipment = ?request.target,
                                priority = ?request.priority,
                                "lower priority signal rejected: a higher priority signal already applied to this target"
                            );
                            on_signal(&request, false, false, true, 0);
                            continue;
                        }

                        let overwrote =
                            self.seen_targets
                                .iter()
                                .any(|&(ref t, seen_zone, prev_tier)| {
                                    t.conflicts_with(&request.target)
                                        && scoped_zones_conflict(seen_zone, request_zone)
                                        && tier_idx > prev_tier
                                });
                        if overwrote {
                            tracing::debug!(
                                target_equipment = ?request.target,
                                priority = ?request.priority,
                                "higher priority signal overwriting earlier signal for same equipment"
                            );
                        }
                        self.seen_targets
                            .push((request.target.clone(), request_zone, tier_idx));

                        let delivered =
                            route_request(&request, equipment, warnings, rejected_control_signals)?;
                        on_signal(&request, delivered, overwrote, false, 0);
                    }
                    DispatchTarget::ByEndUse(end_use) => {
                        // Expand ByEndUse to individual ByName targets per
                        // matching equipment. This ensures seen_targets contains
                        // only homogeneous ByName entries, so conflicts_with
                        // comparisons are reliable across dispatch passes.
                        let mut any_matched = false;
                        let mut any_delivered = false;
                        let mut any_overwrote = false;
                        let mut any_skipped = false;
                        let mut any_non_addressable = 0u64;
                        let prepared_signal = PreparedControlSignal::new(&request.signal);
                        let reach = EndUseReach::of(&request.signal);
                        let request_zone = zone_scoped_signal_zone(&request.signal);

                        for eq in equipment.iter_mut() {
                            if !addressed_by_end_use(&**eq, end_use, reach)
                                || !zone_scoped_signal_matches(&**eq, &request.signal)
                            {
                                continue;
                            }
                            // Matched: the signal was routed at a real target.
                            // An apply failure below is a per-equipment
                            // rejection, NOT a "target not found": the
                            // not-found increment must not fire for it
                            // (mirrors `apply_to_matching`, which marks
                            // delivered on match before applying).
                            any_matched = true;
                            let eq_name = eq.descriptor().name.as_str();

                            let prior_higher = enforce_cross_pass_priority
                                && self.seen_targets.iter().any(
                                    |&(ref t, seen_zone, prev_tier)| {
                                        matches!(
                                            t,
                                            DispatchTarget::ByName(name) if name.as_ref() == eq_name
                                        ) && scoped_zones_conflict(seen_zone, request_zone)
                                            && tier_idx < prev_tier
                                    },
                                );
                            if prior_higher {
                                tracing::debug!(
                                    target_equipment = eq_name,
                                    priority = ?request.priority,
                                    "lower priority ByEndUse signal rejected: a higher priority signal already applied to this target"
                                );
                                any_skipped = true;
                                continue;
                            }

                            // Run the single equipment-owned central gate once
                            // per matched unit. An addressability-only refusal
                            // on a broadcast is structured expected
                            // non-delivery: skip without rejecting, warning, or
                            // entering the priority ledger so a later
                            // lower-priority local control still reaches it.
                            let gate_result = match prepared_signal.evaluate(&**eq) {
                                ControlGateOutcome::NotRemoteDrAddressable => {
                                    any_non_addressable = any_non_addressable.saturating_add(1);
                                    tracing::debug!(
                                        target_equipment = eq_name,
                                        priority = ?request.priority,
                                        "broadcast active DR skipped: HVAC unit is not remote DR addressable"
                                    );
                                    continue;
                                }
                                ControlGateOutcome::Allowed => Ok(()),
                                ControlGateOutcome::Rejected(err) => Err(err),
                            };

                            let overwrote =
                                self.seen_targets
                                    .iter()
                                    .any(|&(ref t, seen_zone, prev_tier)| {
                                        matches!(
                                            t,
                                            DispatchTarget::ByName(name) if name.as_ref() == eq_name
                                        ) && scoped_zones_conflict(seen_zone, request_zone)
                                            && tier_idx > prev_tier
                                    });
                            if overwrote {
                                any_overwrote = true;
                                tracing::debug!(
                                    target_equipment = eq_name,
                                    priority = ?request.priority,
                                    "higher priority signal overwriting earlier signal for same equipment via ByEndUse expansion"
                                );
                            }

                            let by_name: Arc<str> = Arc::from(eq_name);
                            self.seen_targets.push((
                                DispatchTarget::ByName(Arc::clone(&by_name)),
                                request_zone,
                                tier_idx,
                            ));

                            let apply_result =
                                gate_result.and_then(|()| eq.apply_signal(&request.signal));
                            if let Err(err) = apply_result {
                                if matches!(err, HaresError::HostEquipment { .. }) {
                                    return Err(err);
                                }
                                rejected_control_signals.record(by_name.as_ref());
                                warnings.push_from(
                                    "control",
                                    format!("control apply failed for '{by_name}' : {err}"),
                                );
                            } else {
                                any_delivered = true;
                            }
                        }

                        if !any_matched && !any_skipped {
                            rejected_control_signals.record(&format!("{end_use:?}"));
                            warnings.push_from(
                                "control",
                                format!("control target not found by end-use: {end_use:?}"),
                            );
                        }

                        total_non_addressable =
                            total_non_addressable.saturating_add(any_non_addressable);
                        on_signal(
                            &request,
                            any_delivered,
                            any_overwrote,
                            any_skipped,
                            any_non_addressable,
                        );
                    }
                }
            }
        }

        // Code-logic check no simulation input can trigger: ByEndUse targets
        // are expanded to ByName unconditionally above, so a non-ByName entry
        // in the ledger can only be a dispatcher bug: the class of check
        // that stays a debug_assert (input-triggerable invariant enforcement
        // belongs to the always-on checks instead).
        #[cfg(debug_assertions)]
        debug_assert!(
            self.seen_targets
                .iter()
                .all(|(t, _, _)| matches!(t, DispatchTarget::ByName(_))),
            "seen_targets must contain only ByName entries — ByEndUse targets must be expanded before recording"
        );
        Ok(total_non_addressable)
    }
}

fn route_request(
    request: &DispatchRequest,
    equipment: &mut [Box<dyn Equipment>],
    warnings: &mut WarningLog,
    rejected_control_signals: &mut RejectionGate,
) -> Result<bool, HaresError> {
    match &request.target {
        DispatchTarget::ByName(name) => {
            let delivered = apply_to_matching(
                equipment,
                &request.signal,
                warnings,
                rejected_control_signals,
                |eq| eq.descriptor().name.as_str() == &**name,
            )?;
            if !delivered {
                rejected_control_signals.record(name);
                let instance_count = equipment
                    .iter()
                    .filter(|eq| {
                        let n = eq.descriptor().name.as_str();
                        n == &**name || n.starts_with(&format!("{name} #"))
                    })
                    .count();
                if instance_count >= 2 {
                    warnings.push_from(
                        "control",
                        format!(
                            "control target '{name}' is ambiguous: {instance_count} instances exist. Use ByEndUse or a qualified name like '{name} #1'"
                        ),
                    );
                } else {
                    warnings.push_from(
                        "control",
                        format!("control target not found by name: {name}"),
                    );
                }
            }
            Ok(delivered)
        }
        DispatchTarget::ByEndUse(end_use) => {
            let delivered = apply_to_matching(
                equipment,
                &request.signal,
                warnings,
                rejected_control_signals,
                |eq| {
                    addressed_by_end_use(eq, end_use, EndUseReach::of(&request.signal))
                        && zone_scoped_signal_matches(eq, &request.signal)
                },
            )?;
            if !delivered {
                rejected_control_signals.record(&format!("{end_use:?}"));
                warnings.push_from(
                    "control",
                    format!("control target not found by end-use: {end_use:?}"),
                );
            }
            Ok(delivered)
        }
    }
}

fn apply_to_matching(
    equipment: &mut [Box<dyn Equipment>],
    signal: &hares_types::ControlSignal,
    warnings: &mut WarningLog,
    rejected_control_signals: &mut RejectionGate,
    matches: impl Fn(&dyn Equipment) -> bool,
) -> Result<bool, HaresError> {
    let mut delivered = false;
    for eq in equipment.iter_mut() {
        if matches(&**eq) {
            delivered = true;
            if let Err(err) = eq.apply_control(signal) {
                // A host equipment's control failure is fail-closed: it
                // propagates immediately instead of degrading to a warning.
                if matches!(err, HaresError::HostEquipment { .. }) {
                    return Err(err);
                }
                rejected_control_signals.record(&eq.descriptor().name);
                warnings.push_from(
                    "control",
                    format!(
                        "control apply failed for '{}' : {err}",
                        eq.descriptor().name
                    ),
                );
            }
        }
    }
    Ok(delivered)
}
/// Which units a `ByEndUse` target reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndUseReach {
    /// Units whose current end use is the target's.
    Label,
    /// Also every unit whose thermostat serves the target end use's
    /// setpoint, whatever its current mode.
    ThermostatAxis,
}

impl EndUseReach {
    /// A thermostat-setpoint signal (an override, a delta or the release)
    /// moves only the axis its end use names, so it reaches a unit serving
    /// both setpoints in any mode. Every other signal (a mode override, a
    /// power limit, a DR level) acts on the whole unit, so it reaches a unit
    /// only while its current end use is the target's: a cooling
    /// curtailment must never switch off a unit that is heating.
    pub(super) fn of(signal: &ControlSignal) -> Self {
        match signal {
            ControlSignal::ThermalSetpoint { .. }
            | ControlSignal::ThermalSetpointDelta { .. }
            | ControlSignal::ZoneThermalSetpoint { .. }
            | ControlSignal::ZoneThermalSetpointDelta { .. } => Self::ThermostatAxis,
            _ => Self::Label,
        }
    }
}

/// Whether a `ByEndUse(end_use)` target with `reach` addresses `eq`. A unit
/// serving both setpoints relabels its end use by its mode, so the label
/// alone reaches it only while it is in that mode.
pub(super) fn addressed_by_end_use(
    eq: &dyn Equipment,
    end_use: &EndUse,
    reach: EndUseReach,
) -> bool {
    eq.descriptor().end_use == *end_use
        || (reach == EndUseReach::ThermostatAxis
            && ThermostatAxis::of_end_use(end_use)
                .zip(eq.thermostat_axes())
                .is_some_and(|(axis, axes)| axes.serves(axis)))
}

/// Whether a zone-scoped signal addresses a zone this equipment serves.
/// End-use broadcasts fan out by equipment class and mode, but a head zone is
/// the more specific address: composites serving other zones are not targets
/// and must not reject the signal as an unknown-zone application.
fn zone_scoped_signal_zone(signal: &ControlSignal) -> Option<ZoneId> {
    match signal {
        ControlSignal::IdealCapacityForZone(ideal) => Some(ideal.zone),
        ControlSignal::ZoneThermalSetpoint { zone, .. }
        | ControlSignal::ZoneThermalSetpointDelta { zone, .. }
        | ControlSignal::ZoneModeOverride { zone, .. } => Some(*zone),
        _ => None,
    }
}

fn zone_scoped_signal_matches(eq: &dyn Equipment, signal: &ControlSignal) -> bool {
    zone_scoped_signal_zone(signal).is_none_or(|zone| eq.serves_hvac_zone(zone))
}

fn scoped_zones_conflict(a: Option<ZoneId>, b: Option<ZoneId>) -> bool {
    match (a, b) {
        (Some(zone_a), Some(zone_b)) => zone_a == zone_b,
        _ => true,
    }
}

/// Whether two signals can overwrite the same zone-scoped control state.
/// Unscoped signals share their equipment target; two scoped signals share
/// state only when they name the same head zone.
#[cfg(feature = "observe")]
fn zone_scoped_signals_conflict(a: &ControlSignal, b: &ControlSignal) -> bool {
    scoped_zones_conflict(zone_scoped_signal_zone(a), zone_scoped_signal_zone(b))
}

/// Whether a change of the equipment from `before` to `after` takes away
/// a target's equipment: every unit it addresses, or every unit it
/// addresses that declares the capabilities it requires. An end-use
/// target takes its widest reach: a unit serving both setpoints serves
/// either end use.
pub(super) fn target_lost(
    target: &crate::ActorTarget,
    before: &[&dyn Equipment],
    after: &[&dyn Equipment],
) -> bool {
    let reached = |equipment: &[&dyn Equipment], with_capabilities: bool| {
        equipment.iter().any(|eq| {
            let addressed = match &target.target {
                DispatchTarget::ByName(name) => eq.descriptor().name.as_str() == &**name,
                DispatchTarget::ByEndUse(end_use) => {
                    addressed_by_end_use(*eq, end_use, EndUseReach::ThermostatAxis)
                }
            };
            addressed
                && (!with_capabilities
                    || eq
                        .descriptor()
                        .control_capabilities
                        .contains(target.required))
        })
    };
    [false, true].into_iter().any(|with_capabilities| {
        reached(before, with_capabilities) && !reached(after, with_capabilities)
    })
}

/// A target as a warning names it.
pub(super) fn describe_target(target: &DispatchTarget) -> String {
    match target {
        DispatchTarget::ByName(name) => format!("'{name}'"),
        DispatchTarget::ByEndUse(end_use) => format!("end use '{}'", end_use.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::TestEquipment;
    use super::*;
    use hares_control::PriorityTier;
    use hares_types::{ControlCapabilities, telemetry_keys as tk};

    /// Capturing the queued requests, bucketing them and installing them
    /// round-trips the queue exactly: dispatch order (tier ascending, FIFO
    /// within a tier) is preserved, so a restored dwelling re-dispatches the
    /// saved run's requests in the saved run's order.
    #[test]
    fn restore_pending_requests_bucket_and_install_preserve_tier_and_fifo_order() {
        let mut dispatcher = ControlDispatcher::default();
        let signal = || ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        };
        for (name, priority) in [
            ("A", PriorityTier::Schedule),
            ("B", PriorityTier::Grid),
            ("C", PriorityTier::Schedule),
            ("D", PriorityTier::Safety),
        ] {
            dispatcher.queue(DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(name)),
                signal: signal(),
                priority,
            });
        }
        let captured = dispatcher.pending_requests();
        let names: Vec<String> = captured
            .iter()
            .map(|request| match &request.target {
                DispatchTarget::ByName(name) => name.to_string(),
                DispatchTarget::ByEndUse(end_use) => end_use.as_str().to_string(),
            })
            .collect();
        assert_eq!(
            names,
            ["A", "C", "B", "D"],
            "the capture is in dispatch order: tier ascending, FIFO within a tier"
        );

        let mut restored = ControlDispatcher::default();
        restored.install_pending_by_tier(ControlDispatcher::bucket_pending(captured.clone()));
        assert_eq!(restored.pending_requests(), captured);
    }

    #[test]
    fn control_dispatcher_routes_by_tier_schedule_applied_first() {
        let mut dispatcher = ControlDispatcher::default();
        let signal_schedule = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        };
        let signal_grid = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        };

        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Test")),
            signal: signal_grid,
            priority: PriorityTier::Grid,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Test")),
            signal: signal_schedule,
            priority: PriorityTier::Schedule,
        });

        assert_eq!(dispatcher.by_tier[0].len(), 1);
        assert_eq!(dispatcher.by_tier[2].len(), 1);
        assert!(dispatcher.by_tier[1].is_empty());
        assert!(dispatcher.by_tier[3].is_empty());
    }

    #[test]
    fn control_dispatcher_drains_all_tiers_in_order() {
        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("A")),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("B")),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let equipment: &mut [Box<dyn Equipment>] = &mut [];
        dispatcher
            .dispatch_into(equipment, &mut warnings, &mut RejectionGate::new(0, None))
            .expect("the dispatch pass succeeds");

        assert!(dispatcher.by_tier.iter().all(|q| q.is_empty()));
    }

    #[test]
    fn control_dispatcher_higher_priority_wins_over_lower() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();

        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(5000.0)
        );
    }

    #[test]
    fn control_dispatcher_safety_priority_wins_over_all() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();

        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::UserOverride,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 0.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Safety,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(equipment[0].telemetry().get(tk::LAST_POWER_KW), Some(0.0));
    }

    #[test]
    fn control_dispatcher_warns_on_missing_target_by_name() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("NonExistent")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains("control target not found by name")
        );
        assert!(warnings[0].message.contains("NonExistent"));
    }

    #[test]
    fn control_dispatcher_warns_on_missing_target_by_end_use() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains("control target not found by end-use")
        );
        assert!(warnings[0].message.contains("battery"));
    }

    #[test]
    fn control_dispatcher_warns_on_unsupported_signal() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::empty());

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message.contains("control apply failed"));
    }

    #[test]
    fn control_dispatcher_routes_to_custom_end_use() {
        // Create equipment with a custom end use
        let mut eq = TestEquipment::new("HPWH", ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.end_use = EndUse::custom("heat_pump_water_heater");

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::custom("heat_pump_water_heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 2500.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        // Should find the equipment and apply the signal
        assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(2500.0)
        );
    }

    #[test]
    fn control_dispatcher_custom_end_use_misses_different_custom() {
        // Equipment with one custom end use, dispatch to a different custom end use
        let mut eq = TestEquipment::new("HPWH", ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.end_use = EndUse::custom("heat_pump_water_heater");

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::custom("ice_storage")), // Different custom type
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        // Should not find the equipment (different custom end use)
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains("control target not found by end-use")
        );
        assert!(warnings[0].message.contains("ice_storage"));
    }

    #[test]
    fn control_dispatcher_warns_on_missing_custom_end_use() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);
        // Equipment has standard end use, dispatch targets custom end use

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::custom("novel_equipment_type")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains("control target not found by end-use")
        );
        assert!(warnings[0].message.contains("novel_equipment_type"));
    }

    fn addressability_controller(addressable: Option<bool>) -> hares_types::ResolvedHvacController {
        use hares_types::{
            HvacControllerConnectivity, HvacControllerMetadata, HvacControllerWiring,
            RemoteDrAddressability, ResolvedHvacController,
        };
        let connectivity = match addressable {
            Some(true) => HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            Some(false) => HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable,
            },
            None => HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: RemoteDrAddressability::Unspecified,
            },
        };
        ResolvedHvacController::new(
            HvacControllerMetadata::new(connectivity, HvacControllerWiring::Unspecified),
            1.0,
        )
    }

    fn hvac_stub(
        name: &str,
        addressable: Option<bool>,
        capabilities: ControlCapabilities,
    ) -> TestEquipment {
        let mut eq = TestEquipment::new(name, capabilities);
        eq.descriptor.end_use = EndUse::HVAC_HEATING;
        eq.hvac_controller = Some(addressability_controller(addressable));
        eq
    }

    #[test]
    fn broadcast_active_dr_skips_not_addressable_hvac_and_keeps_local_control_reachable() {
        use hares_types::DRLevel;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(hvac_stub(
                "Addressable",
                Some(true),
                ControlCapabilities::DEMAND_RESPONSE,
            )),
            Box::new(hvac_stub(
                "NotAddressable",
                Some(false),
                ControlCapabilities::DEMAND_RESPONSE | ControlCapabilities::POWER_SETPOINT,
            )),
        ];
        let mut warnings = WarningLog::new();
        let mut gate = RejectionGate::new(0, None);
        dispatcher.begin_step();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(300.0),
            },
            priority: PriorityTier::Grid,
        });

        let mut outcomes = Vec::new();
        let skipped = dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut gate,
                |_, delivered, _, _, non_addressable| {
                    outcomes.push((delivered, non_addressable));
                },
            )
            .expect("the broadcast pass succeeds");
        assert_eq!(skipped, 1);
        assert_eq!(outcomes, vec![(true, 1)]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(gate.into_parts().0, 0);
        assert_eq!(
            equipment[0].telemetry().get("last_dr_level"),
            Some(DRLevel::High as u8 as f64),
            "the addressable unit receives the broadcast DR signal"
        );
        assert_eq!(
            equipment[1].telemetry().get("last_dr_level"),
            None,
            "the not-addressable unit never receives the DR signal"
        );

        // A later lower-priority local control in the next pass still reaches
        // the skipped unit: its absence from `seen_targets` is what lets the
        // local control through.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("NotAddressable")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        let mut gate = RejectionGate::new(0, None);
        let skipped = dispatcher
            .dispatch_into(&mut equipment, &mut warnings, &mut gate)
            .expect("the later local pass succeeds");
        assert_eq!(skipped, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(gate.into_parts().0, 0);
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(1000.0),
            "a lower-priority local control reaches the skipped unit"
        );
    }

    #[test]
    fn all_skipped_broadcast_warns_not_and_normal_release_delivers() {
        use hares_types::DRLevel;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(hvac_stub(
            "NotAddressable",
            Some(false),
            ControlCapabilities::DEMAND_RESPONSE,
        ))];
        let mut warnings = WarningLog::new();
        let mut gate = RejectionGate::new(0, None);
        dispatcher.begin_step();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: Some(300.0),
            },
            priority: PriorityTier::Grid,
        });
        let mut delivered = Vec::new();
        let skipped = dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut gate,
                |_, is_delivered, _, _, non_addressable| {
                    delivered.push((is_delivered, non_addressable));
                },
            )
            .expect("the all-skipped broadcast succeeds");
        assert_eq!(skipped, 1);
        assert_eq!(delivered, vec![(false, 1)]);
        assert!(
            warnings.is_empty(),
            "an all-skipped broadcast must not warn about a missing target: {warnings:?}"
        );
        assert_eq!(gate.into_parts().0, 0);

        // An effective Normal release is not active DR, so the same unit
        // receives it normally.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::Normal,
                duration_s: Some(0.0),
            },
            priority: PriorityTier::Grid,
        });
        let mut gate = RejectionGate::new(0, None);
        let skipped = dispatcher
            .dispatch_into(&mut equipment, &mut warnings, &mut gate)
            .expect("the Normal release pass succeeds");
        assert_eq!(skipped, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(gate.into_parts().0, 0);
        assert_eq!(
            equipment[0].telemetry().get("last_dr_level"),
            Some(DRLevel::Normal as u8 as f64)
        );
    }

    #[test]
    fn broadcast_active_dr_without_static_capability_is_not_expected_non_delivery() {
        use hares_types::DRLevel;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(hvac_stub(
            "Ideal HVAC",
            Some(false),
            ControlCapabilities::empty(),
        ))];
        let mut warnings = WarningLog::new();
        let mut gate = RejectionGate::new(0, None);
        dispatcher.begin_step();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(300.0),
            },
            priority: PriorityTier::Grid,
        });

        let skipped = dispatcher
            .dispatch_into(&mut equipment, &mut warnings, &mut gate)
            .expect("the unsupported broadcast is handled as a per-equipment rejection");

        assert_eq!(
            skipped, 0,
            "an unsupported signal is not expected non-delivery"
        );
        assert_eq!(gate.into_parts().0, 1);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].message.contains("unsupported control signal"),
            "the static capability error survives dispatch: {warnings:?}"
        );
    }

    #[test]
    fn invalid_active_dr_broadcast_still_rejects_on_not_addressable_hvac() {
        use hares_types::DRLevel;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(hvac_stub(
            "NotAddressable",
            Some(false),
            ControlCapabilities::DEMAND_RESPONSE,
        ))];
        let mut warnings = WarningLog::new();
        let mut gate = RejectionGate::new(0, None);
        dispatcher.begin_step();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(f64::NAN),
            },
            priority: PriorityTier::Grid,
        });

        let mut outcomes = Vec::new();
        let skipped = dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut gate,
                |_, delivered, _, _, non_addressable| {
                    outcomes.push((delivered, non_addressable));
                },
            )
            .expect("the invalid broadcast is handled as a per-equipment rejection");
        assert_eq!(skipped, 0, "invalid input is not expected non-delivery");
        assert_eq!(outcomes, vec![(false, 0)]);
        assert_eq!(gate.into_parts().0, 1);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].message.contains("must be finite and >= 0"),
            "the central numeric validation error survives dispatch: {warnings:?}"
        );
    }

    #[test]
    fn named_active_dr_on_not_addressable_hvac_still_rejects_with_warning() {
        use hares_types::DRLevel;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(hvac_stub(
            "NotAddressable",
            Some(false),
            ControlCapabilities::DEMAND_RESPONSE,
        ))];
        let mut warnings = WarningLog::new();
        let mut gate = RejectionGate::new(0, None);
        dispatcher.begin_step();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("NotAddressable")),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(300.0),
            },
            priority: PriorityTier::Grid,
        });
        let skipped = dispatcher
            .dispatch_into(&mut equipment, &mut warnings, &mut gate)
            .expect("the named pass succeeds");
        assert_eq!(skipped, 0);
        assert_eq!(gate.into_parts().0, 1);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains("not remote demand-response addressable")
        );
    }

    #[test]
    fn zone_scoped_priority_is_tracked_per_head_across_dispatch_passes() {
        const ZONES: [hares_types::ZoneId; 2] = [hares_types::ZoneId(1), hares_types::ZoneId(2)];
        for target in [
            DispatchTarget::ByName(Arc::from("Composite")),
            DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
        ] {
            let mut composite = hvac_stub(
                "Composite",
                None,
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::THERMAL_SETPOINT,
            );
            composite.served_hvac_zones = Some(&ZONES);
            let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(composite)];
            let mut dispatcher = ControlDispatcher::default();
            let mut warnings = WarningLog::new();
            let mut gate = RejectionGate::new(0, None);
            let request = |zone, setpoint_c, priority| DispatchRequest {
                target: target.clone(),
                signal: ControlSignal::ZoneThermalSetpoint {
                    zone,
                    heating_setpoint_c: Some(setpoint_c),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                priority,
            };

            dispatcher.begin_step();
            dispatcher.queue(request(ZONES[0], 22.0, PriorityTier::UserOverride));
            dispatcher
                .dispatch_into(&mut equipment, &mut warnings, &mut gate)
                .expect("the first dispatch pass succeeds");
            dispatcher.queue(request(ZONES[1], 18.0, PriorityTier::Schedule));
            dispatcher
                .dispatch_into(&mut equipment, &mut warnings, &mut gate)
                .expect("the second dispatch pass succeeds");
            dispatcher.queue(request(ZONES[0], 16.0, PriorityTier::Schedule));
            dispatcher
                .dispatch_into(&mut equipment, &mut warnings, &mut gate)
                .expect("the third dispatch pass succeeds");

            assert_eq!(
                equipment[0].telemetry().get("zone_1_heating_setpoint_c"),
                Some(22.0),
                "a later schedule must not overwrite the same head's override"
            );
            assert_eq!(
                equipment[0].telemetry().get("zone_2_heating_setpoint_c"),
                Some(18.0),
                "an override on one head must not suppress another head's schedule"
            );
        }
    }

    #[test]
    #[cfg(feature = "observe")]
    fn zone_scoped_conflicts_require_the_same_zone_for_every_target_form() {
        let request = |target, zone| DispatchRequest {
            target,
            signal: ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::UserOverride,
        };
        let bedroom = hares_types::ZoneId(1);
        let living = hares_types::ZoneId(2);
        let end_use = DispatchTarget::ByEndUse(EndUse::HVAC_HEATING);
        let named = DispatchTarget::ByName(Arc::from("Composite"));
        let end_use_bedroom = request(end_use.clone(), bedroom);
        let end_use_living = request(end_use.clone(), living);
        let end_use_bedroom_again = request(end_use, bedroom);
        assert!(
            !targets_conflict(&end_use_bedroom, &end_use_living, &[]),
            "end-use controls for different head zones do not conflict"
        );
        assert!(
            targets_conflict(&end_use_bedroom, &end_use_bedroom_again, &[]),
            "end-use controls for the same head zone conflict"
        );

        let named_bedroom = request(named.clone(), bedroom);
        let named_living = request(named.clone(), living);
        let named_bedroom_again = request(named, bedroom);
        assert!(
            !targets_conflict(&named_bedroom, &named_living, &[]),
            "named controls for different head zones do not conflict"
        );
        assert!(
            targets_conflict(&named_bedroom, &named_bedroom_again, &[]),
            "named controls for the same head zone conflict"
        );

        const COMPOSITE_ZONES: [hares_types::ZoneId; 2] =
            [hares_types::ZoneId(1), hares_types::ZoneId(2)];
        let mut composite = hvac_stub("Composite", None, ControlCapabilities::empty());
        composite.served_hvac_zones = Some(&COMPOSITE_ZONES);
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(composite)];
        assert!(
            !targets_conflict(&named_bedroom, &end_use_living, &equipment),
            "named and end-use controls for different head zones do not conflict"
        );
        assert!(
            targets_conflict(&named_bedroom, &end_use_bedroom, &equipment),
            "named and end-use controls for the same head zone conflict"
        );
    }

    #[test]
    fn end_use_reach_covers_every_zone_scoped_signal() {
        let zone = hares_types::ZoneId(2);
        let thermostat_axis_signals = [
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c: Some(1.0),
                cooling_delta_c: None,
            },
        ];
        for signal in &thermostat_axis_signals {
            assert_eq!(
                EndUseReach::of(signal),
                EndUseReach::ThermostatAxis,
                "{signal:?} must reach a unit on either thermostat axis"
            );
        }

        let label_signals = [
            ControlSignal::IdealCapacityForZone(hares_types::IdealZoneCapacity {
                zone,
                capacity_w: 1500.0,
                degraded: false,
            }),
            ControlSignal::ZoneModeOverride {
                zone,
                mode: Some(hares_types::OperatingMode::Heating),
            },
            ControlSignal::ZoneModeOverride { zone, mode: None },
        ];
        for signal in &label_signals {
            assert_eq!(
                EndUseReach::of(signal),
                EndUseReach::Label,
                "{signal:?} must stay on the label-only reach"
            );
        }
    }
}
