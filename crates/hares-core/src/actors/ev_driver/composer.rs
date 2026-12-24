//! ChargingComposer -- evaluates preferences and resolves to a DispatchRequest.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_types::{ControlSignal, HaresError};

use super::preference::{ChargingPreference, Constraint, DecisionContext, PreferenceVote};

/// The composer's carried decision state, checkpointed beside the gate
/// latches: the fields the next decision reads before any new vote lands.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ComposerCarriedState {
    pub last_action: String,
    pub last_resolved_target_soc: Option<f64>,
    pub last_resolved_power_w: Option<f64>,
    pub last_resolved_max_soc: Option<f64>,
    pub last_needed_charge_hours: f64,
}

/// Evaluates a set of ChargingPreference instances and resolves
/// conflicting votes into a single DispatchRequest per timestep.
pub struct ChargingComposer {
    preferences: Vec<Box<dyn ChargingPreference>>,
    scratch: Vec<PreferenceVote>,
    dispatch_target: DispatchTarget,
    last_action: String,
    /// The `target_soc` the most recent `evaluate` resolved — from the
    /// winning constraint-override vote, or the highest-scored
    /// target-bearing vote on the scored path. `None` when the resolution
    /// carried no target (an idle hold, a rate-only vote, or no
    /// preferences). This is decision *input* for the actor's
    /// range-anxiety precedence check ("stand down when the strategy's own
    /// target already covers the anxiety band"), not a dispatch record —
    /// the dispatched signals are whatever `evaluate` wrote to `out`.
    last_resolved_target_soc: Option<f64>,
    /// The `power_w` the most recent `evaluate` resolved (the folded
    /// most-conservative rate across scored votes, or the override vote's
    /// rate). `None` when the resolution carried no rate — a target-only
    /// plan, whose equipment charges toward the target at its own rate.
    /// Read by the actor's range-anxiety precedence check: a resolved
    /// *target* at or above the anxiety band only means "the band is
    /// covered" when the resolved *rate* is not actively discharging or
    /// holding at zero — a rate-bearing strategy (TouAware at peak price,
    /// V2G exporting) can pair a high ceiling with a negative rate, and
    /// the pack is then being driven *away* from the band, not toward it.
    last_resolved_power_w: Option<f64>,
    /// The `max_soc` the most recent `evaluate` resolved (the folded
    /// most-restrictive upper bound across scored votes, or the override
    /// vote's cap). `None` when the resolution carried no cap — the plan's
    /// ceiling is then the resolved target itself. Read by the actor's
    /// range-anxiety precedence check: a resolved target at or above the
    /// anxiety band only means "the band is covered" when the plan cannot
    /// stop below it — a cap under the band (a V2G reserve, a price-tier
    /// ceiling) halts charging at the cap while the target reads high, so
    /// the pack is being held away from the band, not driven toward it.
    last_resolved_max_soc: Option<f64>,
    last_needed_charge_hours: f64,
}

impl ChargingComposer {
    /// The longest vote label the preference vocabulary carries
    /// ("solar:zero_surplus_with_target"): the label side of the
    /// composed-action bound the label buffer pre-sizes for.
    const LONGEST_VOTE_LABEL_LEN: usize = "solar:zero_surplus_with_target".len();

    /// The composed label's bound for this stack: "override:" plus the
    /// longest preference name plus ":" plus the vocabulary's longest
    /// vote label.
    fn label_bound(preferences: &[Box<dyn ChargingPreference>]) -> usize {
        let longest_name = preferences
            .iter()
            .map(|p| p.name().len())
            .max()
            .unwrap_or(0);
        "override:".len() + longest_name + 1 + Self::LONGEST_VOTE_LABEL_LEN
    }

    pub fn new(preferences: Vec<Box<dyn ChargingPreference>>, target_name: &str) -> Self {
        let label_capacity = Self::label_bound(&preferences);
        Self {
            preferences,
            scratch: Vec::with_capacity(8),
            dispatch_target: DispatchTarget::ByName(Arc::from(target_name)),
            last_action: String::with_capacity(label_capacity),
            last_resolved_target_soc: None,
            last_resolved_power_w: None,
            last_resolved_max_soc: None,
            last_needed_charge_hours: f64::INFINITY,
        }
    }

    pub fn last_action(&self) -> &str {
        &self.last_action
    }

    /// The `target_soc` the most recent [`Self::evaluate`] resolved, if any
    /// (see the field's doc for the exact resolution rule). Read by the
    /// EV driver actor's range-anxiety override to decide precedence
    /// against the strategy's own active target.
    pub fn last_resolved_target_soc(&self) -> Option<f64> {
        self.last_resolved_target_soc
    }

    /// The `power_w` the most recent [`Self::evaluate`] resolved, if any
    /// (see the field's doc). `None` means the plan carried no rate — the
    /// equipment charges toward the resolved target at its own rate.
    pub fn last_resolved_power_w(&self) -> Option<f64> {
        self.last_resolved_power_w
    }

    /// The `max_soc` cap the most recent [`Self::evaluate`] resolved, if any
    /// (see the field's doc). `None` means the plan carried no cap — its
    /// effective ceiling is the resolved target itself.
    pub fn last_resolved_max_soc(&self) -> Option<f64> {
        self.last_resolved_max_soc
    }

    /// Whether the SocGate preference (if present) currently allows charging.
    /// Returns `true` if no SocGate is in the preference stack.
    pub fn soc_gate_charging_allowed(&self) -> bool {
        self.preferences
            .iter()
            .filter_map(|p| p.charging_allowed())
            .next()
            .unwrap_or(true)
    }

    /// The number of gating preferences in the stack.
    pub fn gate_count(&self) -> usize {
        self.preferences
            .iter()
            .filter(|p| p.charging_allowed().is_some())
            .count()
    }

    /// The hysteresis latch of every gating preference, in stack order:
    /// the composer's decision state.
    pub fn gate_latches(&self) -> Vec<bool> {
        self.preferences
            .iter()
            .filter_map(|p| p.charging_allowed())
            .collect()
    }

    /// Restores latches saved by [`Self::gate_latches`].
    ///
    /// # Errors
    ///
    /// `HaresError::Io` when the count differs from this stack's gating
    /// preferences: the latches were saved from another strategy.
    pub fn restore_gate_latches(&mut self, latches: &[bool]) -> Result<(), HaresError> {
        let gates = self.gate_count();
        if gates != latches.len() {
            return Err(HaresError::Io(format!(
                "EV driver gate state holds {} latches but the charging strategy has {gates} gates",
                latches.len()
            )));
        }
        for (preference, &allowed) in self
            .preferences
            .iter_mut()
            .filter(|p| p.charging_allowed().is_some())
            .zip(latches)
        {
            preference.restore_charging_allowed(allowed);
        }
        Ok(())
    }

    /// The composer's carried decision state: the last action, the last
    /// resolved target, rate and cap, and the last needed-charge-hours
    /// estimate. The checkpoint carries them so a restore's next decision
    /// reads the saved run's carried state, never the restore's own.
    pub fn carried_state(&self) -> ComposerCarriedState {
        ComposerCarriedState {
            last_action: self.last_action.clone(),
            last_resolved_target_soc: self.last_resolved_target_soc,
            last_resolved_power_w: self.last_resolved_power_w,
            last_resolved_max_soc: self.last_resolved_max_soc,
            last_needed_charge_hours: self.last_needed_charge_hours,
        }
    }

    /// Restores the state [`Self::carried_state`] saved.
    pub fn restore_carried_state(&mut self, state: ComposerCarriedState) {
        self.last_action = state.last_action;
        // The restored label string round-trips at its own length (a
        // serde round-trip carries no capacity), so the buffer re-sizes
        // to the composed label's bound here, at the one-time restore,
        // and the decisions after it allocate nothing for the label.
        self.last_action
            .reserve(Self::label_bound(&self.preferences).saturating_sub(self.last_action.len()));
        self.last_resolved_target_soc = state.last_resolved_target_soc;
        self.last_resolved_power_w = state.last_resolved_power_w;
        self.last_resolved_max_soc = state.last_resolved_max_soc;
        self.last_needed_charge_hours = state.last_needed_charge_hours;
    }

    /// The most recent needed-charge-hours estimate from preferences
    /// (minimum across all preferences), in the telemetry channel's
    /// encoding: finite when any preference produced a finite estimate,
    /// including the ambient-curve fallback the refresh substitutes when
    /// the instantaneous fallback returns `+inf` (see
    /// `refresh_needed_charge_hours`). Returns `0.0` only when no
    /// preference provides any estimate at all (the empty-stack case,
    /// unreachable in production), preserving the channel's finiteness
    /// contract.
    pub fn last_needed_charge_hours(&self) -> f64 {
        if self.last_needed_charge_hours.is_finite() {
            self.last_needed_charge_hours
        } else {
            0.0
        }
    }

    /// Recompute the needed-charge-hours fold across preferences without
    /// emitting a dispatch. The actor calls this once per step, before any
    /// phase arm runs, with a context whose `current_soc` is the *observed*
    /// equipment SOC (telemetry truth) — `evaluate` deliberately does not
    /// fold, because its context carries the driver's perceived SOC for
    /// dispatch and would clobber the observed-based estimate.
    pub(super) fn refresh_needed_charge_hours(
        &mut self,
        ctx: &DecisionContext,
    ) -> Result<(), hares_types::HaresError> {
        let mut fold_value = f64::INFINITY;
        for pref in &self.preferences {
            let hours = pref.needed_charge_hours(ctx)?;
            fold_value = fold_value.min(hours);
        }
        let observed = fold_value;
        // A connected, energized home session with a usable
        // `PackPreconditioning` capability produces a finite supply-aware
        // preheat plus hold-charge estimate even at zero observed derate.
        // `+inf` here comes from the instantaneous fallback when charging is
        // blocked right now and preconditioning cannot bound the session
        // (unmet precondition, heaterless or LUT-equipped pack, unplugged,
        // or de-energized bus). Control consumers read that `+inf` directly
        // (maximum urgency); this cached value feeds the telemetry channel,
        // whose finiteness contract requires a finite encoding, so it falls
        // back to the ambient-curve estimate while the equipment's own
        // `CHARGE_DERATE` and power columns retain the blocked state.
        self.last_needed_charge_hours = if observed.is_finite() {
            observed
        } else {
            let fallback = DecisionContext {
                observed_charge_derate: None,
                ..ctx.clone()
            };
            let mut fold_value = f64::INFINITY;
            for pref in &self.preferences {
                let hours = pref.needed_charge_hours(&fallback)?;
                fold_value = fold_value.min(hours);
            }
            fold_value
        };
        Ok(())
    }

    /// Record the time-to-charge estimate for a plan resolved outside the
    /// preference stack (the actor-level range-anxiety override), so the
    /// `needed_charge_hours` telemetry reflects the plan actually dispatched.
    pub(super) fn set_needed_charge_hours(&mut self, hours: f64) {
        self.last_needed_charge_hours = hours;
    }

    /// Evaluate all preferences and emit a resolved DispatchRequest.
    ///
    /// 1. Check constraints -- first Override wins.
    /// 2. Collect scored votes.
    /// 3. Resolve: highest-scored target_soc, most conservative power_w,
    ///    max min_soc, earliest departure.
    /// 4. Translate to ControlSignal.
    ///
    /// Dispatch-only: the caller's `DecisionContext` carries the driver's
    /// perceived SOC; the needed-charge-hours telemetry fold is refreshed
    /// separately by the actor (see `refresh_needed_charge_hours`).
    pub fn evaluate(&mut self, ctx: &DecisionContext, out: &mut Vec<DispatchRequest>) {
        // Check constraints first
        for pref in &mut self.preferences {
            if let Constraint::Override(vote) = pref.constraint(ctx) {
                self.last_action.clear();
                self.last_action.push_str("override:");
                self.last_action.push_str(pref.name());
                self.last_action.push(':');
                self.last_action.push_str(vote.label);
                self.last_resolved_target_soc = vote.target_soc;
                self.last_resolved_power_w = vote.power_w;
                self.last_resolved_max_soc = vote.max_soc;
                self.emit_vote(ctx, &vote, out);
                return;
            }
        }

        // Collect scored votes
        self.scratch.clear();
        for pref in &mut self.preferences {
            let vote = pref.score(ctx);
            tracing::trace!(
                preference = pref.name(),
                score = vote.score,
                label = vote.label,
                "preference scored"
            );
            self.scratch.push(vote);
        }

        if self.scratch.is_empty() {
            self.last_action.clear();
            self.last_action.push_str("idle:no_preferences");
            self.last_resolved_target_soc = None;
            self.last_resolved_power_w = None;
            self.last_resolved_max_soc = None;
            return;
        }

        let resolved = Self::resolve(&self.scratch);
        self.last_action.clear();
        self.last_action.push_str("resolved:");
        self.last_action.push_str(resolved.label);
        self.last_resolved_target_soc = resolved.target_soc;
        self.last_resolved_power_w = resolved.power_w;
        self.last_resolved_max_soc = resolved.max_soc;
        self.emit_vote(ctx, &resolved, out);
    }

    /// Resolve multiple votes into a single action.
    ///
    /// Fold rules: `power_w`, `min_soc`/`max_soc`, and `departure_hour`
    /// fold unconditionally across all votes (most conservative / most
    /// restrictive / earliest). `target_soc` comes from the highest-scored
    /// vote that carries one — NOT from the overall score winner — so a
    /// targetless rate-vote (`PriceOptimizer`, `SolarTracking`, V2H/V2G
    /// discharge) winning on score cannot erase the ceiling another vote
    /// asserts, and the ceiling does not depend on stack order. Without
    /// this, TouAware at a cheap price resolved to a rate with no target and
    /// the equipment charged toward its `ready_soc` default (1.0) instead of
    /// the strategy's configured ceiling.
    fn resolve(votes: &[PreferenceVote]) -> PreferenceVote {
        let mut best_score = f64::NEG_INFINITY;
        let mut best_target_soc: Option<f64> = None;
        let mut best_target_score = f64::NEG_INFINITY;
        let mut best_label: &str = "idle";
        let mut min_power_w: Option<f64> = None;
        let mut max_min_soc: Option<f64> = None;
        let mut max_max_soc: Option<f64> = None;
        let mut earliest_departure: Option<f64> = None;

        for vote in votes {
            // Score/label winner. `>=` (not `>`): a later vote that *ties* the
            // best score wins the label (and, below, any target it carries)
            // over the earlier vote — under `>` a tie silently kept the
            // earlier vote's label and dropped the later vote's target.
            if vote.score >= best_score {
                best_score = vote.score;
                best_label = vote.label;
            }

            // target_soc from the highest-scored vote that carries one
            // (see doc comment); `>=` so a tied later vote's target wins.
            if let Some(t) = vote.target_soc
                && vote.score >= best_target_score
            {
                best_target_soc = Some(t);
                best_target_score = vote.score;
            }

            // power_w: most conservative (smallest absolute value, preserving sign)
            if let Some(p) = vote.power_w {
                min_power_w = Some(match min_power_w {
                    Some(existing) => {
                        if p.abs() < existing.abs() {
                            p
                        } else {
                            existing
                        }
                    }
                    None => p,
                });
            }

            // min_soc: take max (most restrictive lower bound)
            if let Some(m) = vote.min_soc {
                max_min_soc = Some(match max_min_soc {
                    Some(existing) => existing.max(m),
                    None => m,
                });
            }

            // max_soc: take min (most restrictive upper bound)
            if let Some(m) = vote.max_soc {
                max_max_soc = Some(match max_max_soc {
                    Some(existing) => existing.min(m),
                    None => m,
                });
            }

            // departure: take earliest
            if let Some(d) = vote.departure_hour {
                earliest_departure = Some(match earliest_departure {
                    Some(existing) => existing.min(d),
                    None => d,
                });
            }
        }

        PreferenceVote {
            target_soc: best_target_soc,
            power_w: min_power_w,
            departure_hour: earliest_departure,
            min_soc: max_min_soc,
            max_soc: max_max_soc,
            score: best_score,
            label: best_label,
        }
    }

    /// Emits dispatch requests from a preference vote.
    ///
    /// All signals use `Schedule` tier — matches the central mapping for
    /// `EvSetReadyBy`, `PowerSetpoint`, and `SOCTarget`. The charging
    /// composer operates within the EV driver's schedule-level framework.
    ///
    /// Three ordered steps:
    ///
    /// 1. An idle-shaped vote (no `target_soc` and no `power_w`, regardless
    ///    of `departure_hour` — a departure alone cannot be expressed by any
    ///    of the three signal variants below) dispatches an explicit
    ///    zero-power hold. Dispatching nothing is not neutral: a plugged-in
    ///    EV that receives no instruction charges toward its BMS `ready_soc`
    ///    default at rated power, so actor silence silently meant "charge to
    ///    full" and every idling strategy collapsed to charge-on-plug-in.
    ///    `PowerSetpoint{0}` forces exactly zero charging regardless of any
    ///    perceived-vs-observed SOC divergence (a `SOCTarget{current_soc}`
    ///    hold would degrade to a nonzero trickle the moment the two differ).
    ///
    /// 2. The target-of-record (`EvSetReadyBy` when paired with a departure,
    ///    else `SOCTarget`) is dispatched *before* any rate so a same-step
    ///    rate from step 3 is the later write and is never dropped — the
    ///    equipment applies same-tier signals FIFO, and the `SOCTarget`/
    ///    `EvSetReadyBy` arms clear a prior hold before the rate lands.
    ///
    /// 3. The rate-of-record is dispatched for any `Some(power_w)` -
    ///    including exactly `0.0`, which clamps to `0.0` and is identical in
    ///    effect to the idle hold. There is deliberately no zero-power
    ///    special case: the old early return silently dropped both the rate
    ///    and any target dispatched alongside it.
    fn emit_vote(
        &self,
        ctx: &DecisionContext,
        vote: &PreferenceVote,
        out: &mut Vec<DispatchRequest>,
    ) {
        // 1. Nothing dispatchable — say so explicitly with a hold.
        if vote.target_soc.is_none() && vote.power_w.is_none() {
            out.push(DispatchRequest {
                target: self.dispatch_target.clone(),
                signal: ControlSignal::PowerSetpoint {
                    active_power_w: 0.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                priority: PriorityTier::Schedule,
            });
            return;
        }

        // 2. Target-of-record, dispatched first (see doc comment).
        if let (Some(departure), Some(target)) = (vote.departure_hour, vote.target_soc) {
            out.push(DispatchRequest {
                target: self.dispatch_target.clone(),
                signal: ControlSignal::EvSetReadyBy {
                    departure_hour: departure,
                    target_soc: target,
                },
                priority: PriorityTier::Schedule,
            });
        } else if let Some(target) = vote.target_soc {
            out.push(DispatchRequest {
                target: self.dispatch_target.clone(),
                signal: ControlSignal::SOCTarget {
                    target_soc: target,
                    min_soc: vote.min_soc,
                    max_soc: vote.max_soc,
                },
                priority: PriorityTier::Schedule,
            });
        }

        // 3. Rate-of-record, dispatched second (see doc comment).
        if let Some(unclamped) = vote.power_w {
            // Defense-in-depth: clamp power against equipment context limits.
            // Individual strategies self-clamp, but this output-boundary clamp
            // catches unclamped custom preferences and strategy bugs.
            // OCHRE reference: EV.py:296-300 centralizes power clamping at the
            // equipment level.
            let power = if unclamped > 0.0 {
                unclamped.min(ctx.max_charge_w)
            } else {
                unclamped.max(-ctx.max_discharge_w)
            };

            if (power - unclamped).abs() > 1e-9 {
                tracing::warn!(
                    original_w = unclamped,
                    clamped_w = power,
                    preference = vote.label,
                    max_charge_w = ctx.max_charge_w,
                    max_discharge_w = ctx.max_discharge_w,
                    "PowerSetpoint clamped to context limit",
                );
            }

            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    power_before_clamp = unclamped,
                    power_after_clamp = power,
                    preference = vote.label,
                    "PowerSetpoint clamp applied",
                );
            }

            #[cfg(debug_assertions)]
            {
                // Invariant: when a strategy sets min_soc or max_soc on a discharge
                // vote, the emitted PowerSetpoint must carry that constraint. Strategies
                // that discharge without a SOC floor (e.g. pure price-based TOU) are valid.
                // This check confirms the forwarding code below is not dropping the field.
                if power < 0.0 {
                    if let Some(ms) = vote.min_soc {
                        debug_assert!(
                            (0.0..=1.0).contains(&ms),
                            "min_soc must be in [0, 1], got {ms}"
                        );
                    }
                    if let Some(ms) = vote.max_soc {
                        debug_assert!(
                            (0.0..=1.0).contains(&ms),
                            "max_soc must be in [0, 1], got {ms}"
                        );
                    }
                }
            }
            #[cfg(feature = "observe")]
            {
                if vote.min_soc.is_some() || vote.max_soc.is_some() {
                    tracing::debug!(
                        power_w = power,
                        min_soc = vote.min_soc,
                        max_soc = vote.max_soc,
                        "PowerSetpoint carries SOC constraint",
                    );
                }
            }
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    ev_override_power_propagated = vote.departure_hour.is_some(),
                    power_w = power,
                    preference = vote.label,
                    "PowerSetpoint dispatch with Ready-By coexistence",
                );
            }
            out.push(DispatchRequest {
                target: self.dispatch_target.clone(),
                signal: ControlSignal::PowerSetpoint {
                    active_power_w: power,
                    reactive_power_var: None,
                    min_soc: vote.min_soc,
                    max_soc: vote.max_soc,
                },
                priority: PriorityTier::Schedule,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::testing::TestEnvBuilder;
    use hares_types::{DayFilter, DepartureConstraint};

    fn make_ctx(env: &hares_types::EnvironmentState) -> DecisionContext<'_> {
        DecisionContext {
            current_soc: 0.5,
            capacity_j: 216_000_000.0,
            max_charge_w: 7200.0,
            max_discharge_w: 5000.0,
            env,
            current_minute: 720,
            next_departure_minute: None,
            time_res_minutes: 1.0,
            observed_charge_derate: None,
            pack_preconditioning: None,
            pack_temp_c: None,
            home_plugged_in: false,
        }
    }

    /// A test preference that always returns Override.
    struct OverridePref {
        vote: PreferenceVote,
    }

    impl ChargingPreference for OverridePref {
        fn constraint(&mut self, _ctx: &DecisionContext) -> Constraint {
            Constraint::Override(self.vote.clone())
        }
        fn score(&mut self, _ctx: &DecisionContext) -> PreferenceVote {
            unreachable!("constraint should short-circuit")
        }
        fn name(&self) -> &'static str {
            "override_test"
        }
    }

    /// A test preference that scores with configurable values.
    struct ScoredPref {
        vote: PreferenceVote,
    }

    impl ChargingPreference for ScoredPref {
        fn score(&mut self, _ctx: &DecisionContext) -> PreferenceVote {
            self.vote.clone()
        }
        fn name(&self) -> &'static str {
            "scored_test"
        }
    }

    #[test]
    fn constraint_overrides_preferences() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let override_vote = PreferenceVote {
            target_soc: Some(0.8),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "forced",
        };

        let scored_vote = PreferenceVote {
            target_soc: Some(1.0),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 10.0,
            label: "should_not_win",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(OverridePref {
                vote: override_vote,
            }),
            Box::new(ScoredPref { vote: scored_vote }),
        ];

        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SOCTarget { target_soc, .. } => {
                assert!((target_soc - 0.8).abs() < 1e-9);
            }
            other => panic!("expected SOCTarget, got {other:?}"),
        }
        assert!(composer.last_action().starts_with("override:"));
    }

    #[test]
    fn highest_score_wins() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let low_vote = PreferenceVote {
            target_soc: Some(0.5),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "low",
        };
        let high_vote = PreferenceVote {
            target_soc: Some(0.9),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 5.0,
            label: "high",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref { vote: low_vote }),
            Box::new(ScoredPref { vote: high_vote }),
        ];

        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::SOCTarget { target_soc, .. } => {
                assert!((target_soc - 0.9).abs() < 1e-9);
            }
            other => panic!("expected SOCTarget, got {other:?}"),
        }
    }

    #[test]
    fn conservative_power_resolution() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let big = PreferenceVote {
            target_soc: None,
            power_w: Some(7.2),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 3.0,
            label: "big_power",
        };
        let small = PreferenceVote {
            target_soc: None,
            power_w: Some(3.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "small_power",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref { vote: big }),
            Box::new(ScoredPref { vote: small }),
        ];

        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((active_power_w - 3.0).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    /// An idle-shaped constraint override (the `TimeWindowPref`/`SocGate`/
    /// V2H-V2G soc-floor shape) must dispatch an explicit zero-power hold,
    /// not silence — a plugged-in EV left uninstruenced charges toward its
    /// BMS `ready_soc` default, so silence meant "charge to full".
    #[test]
    fn idle_override_dispatches_explicit_hold() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(OverridePref {
            vote: PreferenceVote::idle("time_window:outside"),
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            1,
            "an idle override must dispatch exactly one explicit hold, got {out:?}"
        );
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    active_power_w.abs() < 1e-9,
                    "the hold must command exactly zero power, got {active_power_w}"
                );
            }
            other => panic!("expected zero-power PowerSetpoint hold, got {other:?}"),
        }
    }

    /// The same contract on the scored path: when every vote idles and the
    /// resolved vote is idle-shaped, an explicit hold dispatches.
    #[test]
    fn all_idle_scores_dispatch_explicit_hold() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref {
                vote: PreferenceVote::idle("price:neutral"),
            }),
            Box::new(ScoredPref {
                vote: PreferenceVote::idle("soc_gate:idle"),
            }),
        ];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert!(
            out.iter().any(|r| matches!(
                &r.signal,
                ControlSignal::PowerSetpoint { active_power_w, .. }
                    if active_power_w.abs() < 1e-9
            )),
            "an all-idle resolution must dispatch an explicit zero-power hold, got {out:?}"
        );
    }

    /// A vote carrying exactly zero power (reachable from `SolarTracking`
    /// with `min_charge_rate_kw: 0.0` and no surplus) must dispatch a
    /// zero-power setpoint — the old code's `abs() < 1e-9` early return
    /// silently dropped it, together with any target dispatched alongside.
    #[test]
    fn zero_power_vote_dispatches_zero_setpoint_not_silence() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let zero_rate_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(0.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "solar:zero_surplus",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: zero_rate_vote,
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            1,
            "a zero-power vote must not be silently dropped"
        );
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(active_power_w.abs() < 1e-9);
            }
            other => panic!("expected zero-power PowerSetpoint, got {other:?}"),
        }
    }

    /// A resolved vote carrying a target AND an exactly-zero rate (the
    /// `SolarSurplus`-with-ceiling shape: a target-bearing vote tied with
    /// `SolarTracking`'s zero-surplus rate) must dispatch BOTH, target
    /// first — the zero rate is not idle-shaped (only `None` is), so the
    /// idle-hold branch must not swallow the target, and the rate branch
    /// must not swallow the target either (the old zero-power early return
    /// did exactly that).
    #[test]
    fn target_with_zero_rate_dispatches_target_then_zero_setpoint() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: PreferenceVote {
                target_soc: Some(0.9),
                power_w: Some(0.0),
                departure_hour: None,
                min_soc: None,
                max_soc: None,
                score: 1.0,
                label: "solar:zero_surplus_with_target",
            },
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            2,
            "a target + zero-rate vote must dispatch both signals, got {out:?}"
        );
        assert!(
            matches!(&out[0].signal, ControlSignal::SOCTarget { target_soc, .. } if (target_soc - 0.9).abs() < 1e-9),
            "the ceiling must be dispatched first, got {out:?}"
        );
        assert!(
            matches!(&out[1].signal, ControlSignal::PowerSetpoint { active_power_w, .. } if active_power_w.abs() < 1e-9),
            "the zero rate must be dispatched second as an explicit zero-power setpoint, got {out:?}"
        );
    }

    /// A resolved vote carrying both a target and a rate (no departure) must
    /// dispatch both — target first so the rate is the later same-step write
    /// and the equipment's hold-clear-on-target lands before the rate. The
    /// old code dispatched only the rate and silently dropped the ceiling.
    #[test]
    fn target_with_rate_dispatches_target_then_rate() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: PreferenceVote {
                target_soc: Some(0.9),
                power_w: Some(3.5),
                departure_hour: None,
                min_soc: None,
                max_soc: None,
                score: 1.0,
                label: "composed",
            },
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            2,
            "target + rate must dispatch both, got {out:?}"
        );
        assert!(
            matches!(&out[0].signal, ControlSignal::SOCTarget { target_soc, .. } if (target_soc - 0.9).abs() < 1e-9),
            "the target must be dispatched first, got {out:?}"
        );
        assert!(
            matches!(&out[1].signal, ControlSignal::PowerSetpoint { active_power_w, .. } if (active_power_w - 3.5).abs() < 1e-9),
            "the rate must be dispatched second, got {out:?}"
        );
    }

    /// A targetless rate-vote winning on score must not erase the ceiling a
    /// lower-scored vote asserts (the `PriceOptimizer`-before-`SocTarget`
    /// stack order): without this rule TouAware at a cheap price charged at
    /// the commanded rate toward the equipment's `ready_soc` default (1.0)
    /// instead of the strategy's configured ceiling.
    #[test]
    fn targetless_rate_winner_keeps_ceiling_target() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // Stack order matters to what this pins: the targetless rate vote
        // is FIRST and out-scores the target vote.
        let rate_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(7.2),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 3.0,
            label: "price:charge",
        };
        let ceiling_vote = PreferenceVote {
            target_soc: Some(0.9),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 0.4,
            label: "soc_target",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref { vote: rate_vote }),
            Box::new(ScoredPref { vote: ceiling_vote }),
        ];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            2,
            "the resolved vote must carry both the ceiling and the rate, got {out:?}"
        );
        assert!(
            matches!(&out[0].signal, ControlSignal::SOCTarget { target_soc, .. } if (target_soc - 0.9).abs() < 1e-9),
            "the ceiling must reach the equipment, got {out:?}"
        );
        assert!(
            matches!(&out[1].signal, ControlSignal::PowerSetpoint { active_power_w, .. } if (active_power_w - 7.2).abs() < 1e-9),
            "the winning rate must reach the equipment, got {out:?}"
        );
    }

    /// A tied score must not drop the later vote's target: the first vote
    /// idles at score 0, the second carries a target at the same score —
    /// the resolved vote must include the target.
    #[test]
    fn tied_vote_target_is_not_dropped() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let idle_vote = PreferenceVote {
            target_soc: None,
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 0.0,
            label: "price:neutral",
        };
        let tied_target_vote = PreferenceVote {
            target_soc: Some(0.9),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 0.0,
            label: "soc_target",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref { vote: idle_vote }),
            Box::new(ScoredPref {
                vote: tied_target_vote,
            }),
        ];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert!(
            out.iter().any(|r| matches!(
                &r.signal,
                ControlSignal::SOCTarget { target_soc, .. } if (target_soc - 0.9).abs() < 1e-9
            )),
            "a tied vote's target must not be silently dropped, got {out:?}"
        );
    }

    #[test]
    fn empty_preferences_idles() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert!(out.is_empty());
        assert_eq!(composer.last_action(), "idle:no_preferences");
    }

    #[test]
    fn needed_charge_hours_returns_minimum_across_preferences() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        struct FixedHours(f64);
        impl ChargingPreference for FixedHours {
            fn score(&mut self, _ctx: &DecisionContext) -> PreferenceVote {
                PreferenceVote {
                    target_soc: Some(0.8),
                    power_w: None,
                    departure_hour: None,
                    min_soc: None,
                    max_soc: None,
                    score: 1.0,
                    label: "fixed",
                }
            }
            fn needed_charge_hours(
                &self,
                _ctx: &DecisionContext,
            ) -> Result<f64, hares_types::HaresError> {
                Ok(self.0)
            }
            fn name(&self) -> &'static str {
                "fixed_hours"
            }
        }

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(FixedHours(5.0)),
            Box::new(FixedHours(3.0)),
            Box::new(FixedHours(7.0)),
        ];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        composer.refresh_needed_charge_hours(&ctx).unwrap();

        assert!(
            (composer.last_needed_charge_hours() - 3.0).abs() < 1e-9,
            "needed_charge_hours must be the minimum (3.0), got {}",
            composer.last_needed_charge_hours()
        );
    }

    #[test]
    fn needed_charge_hours_returns_zero_when_no_preferences_provide_estimate() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        composer.refresh_needed_charge_hours(&ctx).unwrap();

        assert_eq!(
            composer.last_needed_charge_hours(),
            0.0,
            "no preferences → 0.0 (not f64::INFINITY)"
        );
    }

    #[test]
    fn power_setpoint_carries_soc_constraints_from_v2g_v2h() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let discharge_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(-5.0),
            departure_hour: None,
            min_soc: Some(0.2),
            max_soc: None,
            score: 2.0,
            label: "v2h:discharging",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: discharge_vote,
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint {
                active_power_w,
                min_soc,
                max_soc,
                ..
            } => {
                assert!((active_power_w - (-5.0)).abs() < 1e-9);
                assert_eq!(*min_soc, Some(0.2));
                assert_eq!(*max_soc, None);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn power_setpoint_without_soc_constraints_passes_none() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // Simulate a strategy like SolarTracking that produces positive power
        // (charge) without any SOC constraints.
        let charge_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(3.5),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "solar:charging",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> =
            vec![Box::new(ScoredPref { vote: charge_vote })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint {
                active_power_w,
                min_soc,
                max_soc,
                ..
            } => {
                assert!((active_power_w - 3.5).abs() < 1e-9);
                assert_eq!(*min_soc, None);
                assert_eq!(*max_soc, None);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn charge_power_clamped_to_max_charge_w() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // Unclamped preference: emits 999 kW charge power, well above the
        // 7.2 kW equipment limit.
        let unclamped_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(999_000.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "unclamped:charge",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: unclamped_vote,
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (active_power_w - ctx.max_charge_w).abs() < 1e-9,
                    "expected clamped power {expected}, got {active_power_w}",
                    expected = ctx.max_charge_w,
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn discharge_power_clamped_to_max_discharge_w() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // Unclamped preference: emits -999 kW discharge power, well below the
        // -5.0 kW equipment limit (5000 W).
        let unclamped_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(-999_000.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "unclamped:discharge",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: unclamped_vote,
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (active_power_w - (-ctx.max_discharge_w)).abs() < 1e-9,
                    "expected clamped power {expected}, got {active_power_w}",
                    expected = -ctx.max_discharge_w,
                );
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn power_within_limits_passes_through_unchanged() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // Charge power within equipment limit (3.0 kW < 7.2 kW max_charge).
        let charge_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(3.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "within_limit:charge",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> =
            vec![Box::new(ScoredPref { vote: charge_vote })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((active_power_w - 3.0).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }

        // Discharge power within equipment limit (-3.0 kW, magnitude < 5.0 kW max_discharge).
        let discharge_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(-3.0),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 1.0,
            label: "within_limit:discharge",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(ScoredPref {
            vote: discharge_vote,
        })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(out.len(), 1);
        match &out[0].signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((active_power_w - (-3.0)).abs() < 1e-9);
            }
            other => panic!("expected PowerSetpoint, got {other:?}"),
        }
    }

    #[test]
    fn override_with_both_departure_and_power_emits_two_signals() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let vote = PreferenceVote {
            target_soc: Some(0.9),
            power_w: Some(7.2),
            departure_hour: Some(7.0),
            min_soc: None,
            max_soc: None,
            score: 10.0,
            label: "departure:urgent",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(OverridePref { vote })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            2,
            "expected 2 dispatch requests (EvSetReadyBy + PowerSetpoint), got {}",
            out.len()
        );

        let has_ready_by = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }));
        let has_power = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }));

        assert!(has_ready_by, "expected EvSetReadyBy in output");
        assert!(has_power, "expected PowerSetpoint in output");

        // Verify the EvSetReadyBy signal has the correct values
        let ready_by = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }))
            .unwrap();
        match &ready_by.signal {
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                assert!((departure_hour - 7.0).abs() < 1e-9);
                assert!((target_soc - 0.9).abs() < 1e-9);
            }
            _ => unreachable!(),
        }

        // Verify the PowerSetpoint signal carries the correct power
        let power_req = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }))
            .unwrap();
        match &power_req.signal {
            ControlSignal::PowerSetpoint {
                active_power_w,
                min_soc,
                max_soc,
                ..
            } => {
                assert!((active_power_w - 7.2).abs() < 1e-9);
                assert_eq!(*min_soc, None);
                assert_eq!(*max_soc, None);
            }
            _ => unreachable!(),
        }

        // Both signals should carry the same source and Schedule tier
        assert_eq!(ready_by.priority, PriorityTier::Schedule);
        assert_eq!(power_req.priority, PriorityTier::Schedule);
    }

    #[test]
    fn override_with_departure_only_emits_ev_set_ready_by() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        let vote = PreferenceVote {
            target_soc: Some(0.9),
            power_w: None,
            departure_hour: Some(7.0),
            min_soc: None,
            max_soc: None,
            score: 10.0,
            label: "departure:urgent",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(OverridePref { vote })];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        assert_eq!(
            out.len(),
            1,
            "departure-only vote should produce a single dispatch request"
        );
        match &out[0].signal {
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                assert!((departure_hour - 7.0).abs() < 1e-9);
                assert!((target_soc - 0.9).abs() < 1e-9);
            }
            other => panic!("expected EvSetReadyBy, got {other:?}"),
        }
    }

    #[test]
    fn scored_votes_merge_departure_and_power_into_two_signals() {
        let env = TestEnvBuilder::new().build();
        let ctx = make_ctx(&env);

        // One preference provides departure_hour, another provides power_w.
        // resolve() merges them: departure from the first, power from the second.
        let departure_vote = PreferenceVote {
            target_soc: Some(0.85),
            power_w: None,
            departure_hour: Some(6.5),
            min_soc: None,
            max_soc: None,
            score: 5.0,
            label: "departure:planned",
        };
        let power_vote = PreferenceVote {
            target_soc: None,
            power_w: Some(3.5),
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 2.0,
            label: "solar:charging",
        };
        // A third vote with higher score supplies the target_soc winner but
        // does NOT supply power or departure — the resolved result should
        // carry: target_soc from this vote (highest score), departure from
        // departure_vote (earliest), power from power_vote (most conservative).
        let high_score_vote = PreferenceVote {
            target_soc: Some(0.95),
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 10.0,
            label: "high_score",
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![
            Box::new(ScoredPref {
                vote: departure_vote,
            }),
            Box::new(ScoredPref { vote: power_vote }),
            Box::new(ScoredPref {
                vote: high_score_vote,
            }),
        ];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        // Resolved vote: target_soc=0.95 (high_score wins), departure=6.5,
        // power=3.5 — should produce both EvSetReadyBy + PowerSetpoint.
        assert_eq!(
            out.len(),
            2,
            "merged departure+power should produce 2 dispatch requests, got {}",
            out.len()
        );

        let has_ready_by = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }));
        let has_power = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }));

        assert!(has_ready_by, "expected EvSetReadyBy in output");
        assert!(has_power, "expected PowerSetpoint in output");

        // EvSetReadyBy should carry the winning target_soc (0.95) and departure (6.5)
        let ready_by = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }))
            .unwrap();
        match &ready_by.signal {
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                assert!(
                    (departure_hour - 6.5).abs() < 1e-9,
                    "departure should be 6.5, got {departure_hour}"
                );
                assert!(
                    (target_soc - 0.95).abs() < 1e-9,
                    "target_soc should be 0.95 (winning score), got {target_soc}"
                );
            }
            _ => unreachable!(),
        }

        // PowerSetpoint should carry the power (3.5 kW)
        let power_req = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }))
            .unwrap();
        match &power_req.signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!((active_power_w - 3.5).abs() < 1e-9);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn departure_deadline_override_emits_both_ev_set_ready_by_and_power_setpoint() {
        let env = TestEnvBuilder::new().build();
        // Departure at 7:00 AM (420 min), current time (env default) is midnight
        // 10°C default → effective_efficiency ≈ 0.81
        // SOC 0.2 → 0.9 target, needed ≈ 7.2h, 7h available
        // 7h < 7.2 * 1.2 = 8.6h → urgency fires
        // Context with max_charge_w = 7.2
        let ctx = DecisionContext {
            current_soc: 0.2,
            capacity_j: 216_000_000.0,
            max_charge_w: 7200.0,
            max_discharge_w: 5000.0,
            env: &env,
            current_minute: 0,
            next_departure_minute: Some(420),
            time_res_minutes: 1.0,
            observed_charge_derate: None,
            pack_preconditioning: None,
            pack_temp_c: None,
            home_plugged_in: false,
        };

        let departure_pref = crate::actors::ev_driver::departure::DepartureDeadline {
            schedule: vec![DepartureConstraint {
                day_filter: DayFilter::Any,
                departure_minute: 420,
                target_soc: 0.9,
            }],
            target_soc: 0.9,
            efficiency: 0.9,
            buffer_hours: 0.0,
        };

        let prefs: Vec<Box<dyn ChargingPreference>> = vec![Box::new(departure_pref)];
        let mut composer = ChargingComposer::new(prefs, "ev1");
        let mut out = Vec::new();
        composer.evaluate(&ctx, &mut out);

        // The urgency Override sets both departure_hour and power_w.
        // The composer must propagate both — not return early after EvSetReadyBy.
        assert_eq!(
            out.len(),
            2,
            "urgency Override with both fields must produce 2 dispatch requests, got {}",
            out.len()
        );

        let has_ready_by = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }));
        let has_power = out
            .iter()
            .any(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }));

        assert!(has_ready_by, "urgency Override must emit EvSetReadyBy");
        assert!(
            has_power,
            "urgency Override must emit PowerSetpoint with max_charge_w"
        );

        // The PowerSetpoint must carry max_charge_w (the scheduler's urgency power)
        let power_req = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::PowerSetpoint { .. }))
            .unwrap();
        match &power_req.signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                assert!(
                    (active_power_w - 7200.0).abs() < 1e-9,
                    "urgency PowerSetpoint must be max_charge_w (7200 W), got {active_power_w}"
                );
            }
            _ => unreachable!(),
        }

        // EvSetReadyBy must carry the departure hour (7:00 → 7.0 h) and target SOC
        let ready_by = out
            .iter()
            .find(|r| matches!(r.signal, ControlSignal::EvSetReadyBy { .. }))
            .unwrap();
        match &ready_by.signal {
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                assert!(
                    (departure_hour - 7.0).abs() < 1e-9,
                    "departure_hour should be 7.0, got {departure_hour}"
                );
                assert!(
                    (target_soc - 0.9).abs() < 1e-9,
                    "target_soc should be 0.9, got {target_soc}"
                );
            }
            _ => unreachable!(),
        }

        assert_eq!(ready_by.priority, PriorityTier::Schedule);
        assert_eq!(power_req.priority, PriorityTier::Schedule);
    }
}
