//! ChargingPreference trait and supporting types for composable EV charging decisions.

use hares_equipment::PackPreconditioning;
use hares_types::EnvironmentState;

use super::efficiency::temp_efficiency_multiplier;

/// Context passed to each preference for per-step evaluation.
#[derive(Clone, Debug)]
pub struct DecisionContext<'a> {
    pub current_soc: f64,
    pub capacity_j: f64,
    pub max_charge_w: f64,
    pub max_discharge_w: f64,
    pub env: &'a EnvironmentState,
    pub current_minute: u16,
    pub next_departure_minute: Option<u16>,
    pub time_res_minutes: f64,
    /// The equipment's own published cold-charge capability factor
    /// (`CHARGE_DERATE` telemetry, [0..1]) when the equipment is
    /// observable; `None` when no equipment telemetry is live (the
    /// ambient-curve fallback applies). This is the equipment's physical
    /// state, not a driver belief: `0.0` means the pack cannot accept
    /// charge right now (at or below the plating cutoff). On a connected,
    /// energized home session with a usable `pack_preconditioning`
    /// capability, `needed_charge_hours_to_target` bounds the session by
    /// the finite supply-aware preheat plus hold-charge time. On the
    /// instantaneous fallback (unmet precondition, heaterless or
    /// LUT-equipped pack, unplugged, or de-energized bus), `0.0` returns
    /// `+inf` rather than falling back to the ambient driving-range curve.
    pub observed_charge_derate: Option<f64>,
    /// The target EV's nameplate pack-preconditioning capability when the
    /// equipment publishes one (omitted for LUT-equipped EVs whose charging
    /// curve bypasses the linear temperature ramp). `None` leaves the
    /// estimate on its instantaneous bound (the `1/derate` behavior for a
    /// derated pack, and `+inf` at zero derate).
    pub pack_preconditioning: Option<PackPreconditioning>,
    /// The target EV's observed pack temperature (`BATTERY_TEMP_C`
    /// telemetry), `None` when the equipment telemetry is not live. The
    /// preconditioning estimate needs it to size the warm-up; a missing
    /// reading makes the estimate fall back to its instantaneous bound.
    pub pack_temp_c: Option<f64>,
    /// True while the vehicle is physically connected to the home EVSE
    /// (`DriverPhase::HomePluggedIn`). The preconditioning estimate also
    /// requires the grid bus energized (`GridState::bus_energized` on the
    /// main bus): a heater with no supply cannot warm the pack.
    pub home_plugged_in: bool,
}

/// A preference's recommendation for this timestep.
#[derive(Clone, Debug)]
pub struct PreferenceVote {
    pub target_soc: Option<f64>,
    /// Positive = charge, negative = discharge.
    pub power_w: Option<f64>,
    pub departure_hour: Option<f64>,
    pub min_soc: Option<f64>,
    pub max_soc: Option<f64>,
    /// 0 = neutral, higher = stronger recommendation.
    pub score: f64,
    pub label: &'static str,
}

impl PreferenceVote {
    pub fn idle(label: &'static str) -> Self {
        Self {
            target_soc: None,
            power_w: None,
            departure_hour: None,
            min_soc: None,
            max_soc: None,
            score: 0.0,
            label,
        }
    }
}

/// Hard constraint that short-circuits the scoring pipeline.
pub enum Constraint {
    /// No constraint -- proceed to scoring.
    Inactive,
    /// Override all other preferences with this vote.
    Override(PreferenceVote),
}

/// A composable charging preference that can express hard constraints
/// and scored recommendations.
pub trait ChargingPreference: Send + Sync {
    /// Check for a hard constraint that overrides scoring.
    fn constraint(&mut self, _ctx: &DecisionContext) -> Constraint {
        Constraint::Inactive
    }

    /// Score this preference given the current context.
    fn score(&mut self, ctx: &DecisionContext) -> PreferenceVote;

    /// Human-readable name for telemetry.
    fn name(&self) -> &'static str;

    /// Whether this preference currently allows charging. Returns `None`
    /// for preferences that don't manage charge/no-charge gating.
    fn charging_allowed(&self) -> Option<bool> {
        None
    }

    /// Sets the gating state [`Self::charging_allowed`] reports, for a
    /// driver restoring or taking over another's decision state. Called
    /// only on preferences that report `Some`.
    fn restore_charging_allowed(&mut self, _allowed: bool) {}

    /// Estimated hours needed to reach target SOC from current state.
    /// Returns `Ok(f64::INFINITY)` for preferences that don't produce a
    /// time-to-charge estimate. The composer aggregates by taking the
    /// minimum across all preferences.
    ///
    /// # Errors
    /// A non-negative-finite-or-+inf estimate is enforced in every build;
    /// an estimate bug (NaN, negative) is a typed error.
    fn needed_charge_hours(&self, _ctx: &DecisionContext) -> Result<f64, hares_types::HaresError> {
        Ok(f64::INFINITY)
    }
}

/// Minutes from `current_minute` until `target_minute`, wrapping past
/// midnight (a departure minute earlier in the day than the current time is
/// the *next* day's departure). Returns a full 1440 for a target equal to
/// the current minute: "departing now" leaves no charging time before the
/// next departure window.
///
/// Single home for the wraparound arithmetic: `DepartureDeadline`'s urgency
/// computation and the actor's range-anxiety urgency gate both measure time
/// to departure, so they must not drift apart.
pub(super) fn minutes_until(current_minute: u16, target_minute: u32) -> f64 {
    let diff = i64::from(target_minute) - i64::from(current_minute);
    if diff > 0 {
        diff as f64
    } else {
        (diff + 1440) as f64
    }
}

/// Hours needed to charge from the context's current SOC to `target_soc` at
/// the max charge rate, rounded up to the nearest timestep to avoid
/// underestimating charge time.
///
/// Single source of truth for time-to-charge estimates: `SocTarget`,
/// `SocGate`, and `DepartureDeadline` all report through here so the
/// estimates cannot drift between preferences.
///
/// Applies `temp_efficiency_multiplier` to the base charging efficiency to
/// account for temperature-dependent degradation of charging acceptance
/// (cold weather reduces BMS acceptance rate, thermal conditioning draws
/// power, and internal resistance increases). The multiplier is the same
/// piecewise-linear fleet-average curve from `efficiency.rs`, originally
/// calibrated for driving energy consumption (AAA 2019, Geotab 2020,
/// DOE/Argonne 2024, Recurrent Auto) but applicable to charging because
/// the same physical mechanisms (electrochemical kinetics, resistive
/// heating, thermal management) degrade both driving and charging efficiency
/// at low temperatures.
pub(super) fn needed_charge_hours_to_target(
    target_soc: f64,
    charging_efficiency: f64,
    ctx: &DecisionContext,
) -> Result<f64, hares_types::HaresError> {
    let soc_gap = (target_soc - ctx.current_soc).max(0.0);
    let energy_j = soc_gap * ctx.capacity_j;
    if energy_j <= 0.0 {
        return Ok(0.0);
    }
    if ctx.max_charge_w <= 0.0 || charging_efficiency <= 0.0 {
        return Ok(f64::INFINITY);
    }
    // Preconditioning estimate: a derated pack on a connected, energized
    // home session whose heater can actually warm it is bounded by the
    // supply-aware preheat plus hold-charge time, never by the 1/derate
    // singularity. Any unmet precondition (no capability, unplugged,
    // de-energized bus, no heater, a threshold at or below the plating
    // cutoff, net heat at or below zero, or no observed pack temperature)
    // falls through to the instantaneous bound below.
    if let Some(derate) = ctx.observed_charge_derate
        && derate < 1.0
        && let Some(raw_hours) = preconditioning_raw_hours(energy_j, ctx)
    {
        return finalize_estimate(raw_hours, energy_j, ctx);
    }
    // Cold-charge capability: the equipment's own published derate when
    // observable (one source of truth with the model that actually moves
    // the power), else the ambient driving-range curve. In this
    // instantaneous fallback, zero derate means charging is physically
    // impossible right now and returns infinite needed hours. With a
    // positive derate the estimate is the instantaneous-capability bound:
    // conservative in the safe
    // direction (the pack warms while charging, so the realized session is
    // faster than the estimate — an over-estimate charges earlier, never
    // strands the driver).
    //
    // The `derate >= 1.0` full-capability path (and the unobserved
    // equipment ambient path) executes this arithmetic verbatim, so a warm
    // pack's estimate stays bit-for-bit identical to the pre-preconditioning
    // formula.
    let effective_efficiency = match ctx.observed_charge_derate {
        Some(derate) if derate > 0.0 => charging_efficiency * derate,
        Some(0.0) => return Ok(f64::INFINITY),
        // Unobserved equipment (no EV registered): the ambient curve —
        // calibrated for driving energy consumption (AAA 2019, Geotab
        // 2020, DOE/Argonne 2024, Recurrent Auto) but applicable to
        // charging because the same physical mechanisms degrade both.
        _ => charging_efficiency / temp_efficiency_multiplier(ctx.env.weather.outdoor_temp_c),
    };
    // Joules over watts is seconds; once to the hours the estimate
    // reports.
    let raw_hours = energy_j / (ctx.max_charge_w * effective_efficiency) / 3600.0;
    finalize_estimate(raw_hours, energy_j, ctx)
}

/// The conservative two-term preconditioning estimate in raw (unrounded)
/// hours: the time to warm the pack from its observed temperature to the
/// heater threshold at the net heating rate, plus the time to add the
/// target energy at the hold-temperature charge derate. Returns `None`
/// when any preconditioning precondition is unmet, so the caller falls
/// back to the instantaneous bound verbatim.
///
/// The heater draw is capped by the AC charger headroom left after the
/// hold-temperature charge leg (`P_ch_h`), the same composition the EV
/// equipment's own charge step applies: a small L1 circuit cannot feed the
/// full nameplate heater and the charge leg at once. The net rate
/// `Q_net = H_h - UA * (threshold - ambient)` can be non-positive in deep
/// cold, where ambient losses outrun the capped heater; the estimate then
/// cannot promise a warm-up and returns `None`.
fn preconditioning_raw_hours(energy_j: f64, ctx: &DecisionContext) -> Option<f64> {
    let capability = ctx.pack_preconditioning?;
    if !ctx.home_plugged_in || !ctx.env.grid.bus_energized(hares_types::BusId::MAIN) {
        return None;
    }
    let pack_temp_c = ctx.pack_temp_c?;
    if capability.heater_power_w <= 0.0 || capability.charge_derate_at_threshold <= 0.0 {
        return None;
    }
    // AC power the charge leg draws once the pack sits at the heater
    // threshold, leaving the rest of the circuit for the heater.
    let p_ch_h_w = ctx.max_charge_w * capability.charge_derate_at_threshold;
    let heater_headroom_dc_w =
        capability.charging_efficiency * (ctx.max_charge_w - p_ch_h_w).max(0.0);
    let heater_dc_w = capability.heater_power_w.min(heater_headroom_dc_w);
    let ambient_c = ctx.env.weather.outdoor_temp_c;
    let q_loss_w =
        capability.pack_ua_w_per_k * (capability.heater_threshold_c - ambient_c).max(0.0);
    let q_net_w = heater_dc_w - q_loss_w;
    if q_net_w <= 0.0 {
        return None;
    }
    let t_preheat_h = capability.pack_thermal_mass_j_per_k
        * (capability.heater_threshold_c - pack_temp_c).max(0.0)
        / q_net_w
        / 3600.0;
    let t_hold_h = energy_j
        / (ctx.max_charge_w
            * capability.charging_efficiency
            * capability.charge_derate_at_threshold)
        / 3600.0;
    Some(t_preheat_h + t_hold_h)
}

/// Rounds a raw hours estimate up to the next timestep and validates it
/// against the channel's contract: non-negative finite or +inf. NaN and
/// negatives are estimate bugs (a zero efficiency makes 0/0 reachable), so
/// the bound is a typed error in every build profile.
fn finalize_estimate(
    raw_hours: f64,
    energy_j: f64,
    ctx: &DecisionContext,
) -> Result<f64, hares_types::HaresError> {
    let hours = if ctx.time_res_minutes > 0.0 {
        let step_hours = ctx.time_res_minutes / 60.0;
        (raw_hours / step_hours).ceil() * step_hours
    } else {
        raw_hours
    };
    if hours.is_nan() || hours < 0.0 || hours == f64::NEG_INFINITY {
        return Err(hares_types::HaresError::InvalidState(format!(
            "needed_charge_hours: result must be a non-negative finite number or +inf; \
             got hours={hours}, raw_hours={raw_hours}, energy_j={energy_j}, max_charge_w={}",
            ctx.max_charge_w
        )));
    }
    Ok(hours)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::testing::TestEnvBuilder;

    /// A connected home preconditioning capability with a positive heater
    /// and a chargeable threshold: the defaults' 5 kW heater, a 60 kWh
    /// pack's derived thermal mass and loss coefficient, a 5 °C threshold
    /// on the 0/10 °C derate ramp (so the hold derate is 0.5), and the 0.9
    /// onboard efficiency.
    fn capability() -> PackPreconditioning {
        PackPreconditioning {
            heater_power_w: 5000.0,
            pack_thermal_mass_j_per_k: 480_000.0,
            pack_ua_w_per_k: 15.7,
            heater_threshold_c: 5.0,
            charge_derate_at_threshold: 0.5,
            charging_efficiency: 0.9,
        }
    }

    fn base_ctx(env: &EnvironmentState) -> DecisionContext<'_> {
        DecisionContext {
            current_soc: 0.2,
            capacity_j: 216_000_000.0,
            max_charge_w: 7200.0,
            max_discharge_w: 7200.0,
            env,
            current_minute: 0,
            next_departure_minute: None,
            time_res_minutes: 1.0,
            observed_charge_derate: None,
            pack_preconditioning: None,
            pack_temp_c: None,
            home_plugged_in: false,
        }
    }

    /// The preconditioning two-term estimate from first principles: the
    /// warm-up time at the net heating rate plus the hold-charge time at
    /// the threshold derate, with the heater capped by the AC charger
    /// headroom left after the hold-temperature charge leg.
    fn two_term_hours(
        energy_j: f64,
        max_charge_w: f64,
        cap: PackPreconditioning,
        pack_temp_c: f64,
        ambient_c: f64,
    ) -> f64 {
        let p_ch_h_w = max_charge_w * cap.charge_derate_at_threshold;
        let heater_headroom_dc_w = cap.charging_efficiency * (max_charge_w - p_ch_h_w).max(0.0);
        let heater_dc_w = cap.heater_power_w.min(heater_headroom_dc_w);
        let q_loss_w = cap.pack_ua_w_per_k * (cap.heater_threshold_c - ambient_c).max(0.0);
        let q_net_w = heater_dc_w - q_loss_w;
        let t_preheat_h = cap.pack_thermal_mass_j_per_k
            * (cap.heater_threshold_c - pack_temp_c).max(0.0)
            / q_net_w
            / 3600.0;
        let t_hold_h = energy_j
            / (max_charge_w * cap.charging_efficiency * cap.charge_derate_at_threshold)
            / 3600.0;
        t_preheat_h + t_hold_h
    }

    fn round_up(raw_hours: f64, time_res_minutes: f64) -> f64 {
        if time_res_minutes > 0.0 {
            let step_hours = time_res_minutes / 60.0;
            (raw_hours / step_hours).ceil() * step_hours
        } else {
            raw_hours
        }
    }

    /// The pre-preconditioning estimate, reproduced verbatim: the reference
    /// the `derate >= 1.0` fast path must match bit for bit.
    fn legacy_hours(
        target_soc: f64,
        current_soc: f64,
        capacity_j: f64,
        max_charge_w: f64,
        charging_efficiency: f64,
        derate: f64,
        time_res_minutes: f64,
    ) -> f64 {
        let energy_j = (target_soc - current_soc).max(0.0) * capacity_j;
        if energy_j <= 0.0 {
            return 0.0;
        }
        if max_charge_w <= 0.0 || charging_efficiency <= 0.0 {
            return f64::INFINITY;
        }
        let effective_efficiency = charging_efficiency * derate;
        let raw_hours = energy_j / (max_charge_w * effective_efficiency) / 3600.0;
        round_up(raw_hours, time_res_minutes)
    }

    /// A full-capability derate (`>= 1.0`) executes the exact legacy
    /// arithmetic and timestep rounding, so warm-pack estimates stay
    /// bit-for-bit identical to the pre-preconditioning formula across a
    /// deterministic SOC/energy/timestep matrix. This is the parity guard
    /// that protects the warm-pack golden outputs.
    #[test]
    fn full_capability_derate_matches_the_legacy_formula_bit_for_bit() {
        let env = TestEnvBuilder::new().outdoor_temp(-7.0).build();
        for derate in [1.0, 1.000_000_1, 1.5, 2.0] {
            for (soc, target) in [(0.1, 0.9), (0.2, 0.8), (0.5, 1.0), (0.0, 0.5)] {
                for time_res in [1.0, 5.0, 15.0, 0.0] {
                    let mut ctx = base_ctx(&env);
                    ctx.current_soc = soc;
                    ctx.observed_charge_derate = Some(derate);
                    ctx.time_res_minutes = time_res;
                    // A capability is attached but must be ignored on the
                    // full-capability path.
                    ctx.pack_preconditioning = Some(capability());
                    ctx.pack_temp_c = Some(-20.0);
                    ctx.home_plugged_in = true;

                    let result = needed_charge_hours_to_target(target, 0.9, &ctx).unwrap();
                    let legacy = legacy_hours(
                        target,
                        soc,
                        ctx.capacity_j,
                        ctx.max_charge_w,
                        0.9,
                        derate,
                        time_res,
                    );
                    assert_eq!(
                        result.to_bits(),
                        legacy.to_bits(),
                        "derate {derate}, soc {soc}->{target}, time_res {time_res}: the \
                         full-capability fast path must reproduce the legacy estimate bit for \
                         bit; got {result}, legacy {legacy}"
                    );
                }
            }
        }
    }

    /// A derated pack with no preconditioning capability keeps the
    /// instantaneous bound: half derate doubles the estimate, and a zero
    /// derate is infinite (charging physically impossible right now).
    #[test]
    fn no_preconditioning_derate_keeps_the_instantaneous_bound() {
        let env = TestEnvBuilder::new().outdoor_temp(-20.0).build();
        let heaterless = Some(PackPreconditioning {
            heater_power_w: 0.0,
            ..capability()
        });
        for (name, pack_preconditioning) in [("no capability", None), ("zero heater", heaterless)] {
            let mut half = base_ctx(&env);
            half.observed_charge_derate = Some(0.5);
            half.pack_preconditioning = pack_preconditioning;
            half.pack_temp_c = Some(-20.0);
            half.home_plugged_in = true;
            let hours = needed_charge_hours_to_target(0.9, 0.9, &half).unwrap();
            let energy_j = (0.9 - 0.2) * half.capacity_j;
            let expected = round_up(energy_j / (half.max_charge_w * 0.9 * 0.5) / 3600.0, 1.0);
            assert!(
                (hours - expected).abs() < 1e-9,
                "{name}: a 0.5 derate without a usable heater must keep the doubled \
                 instantaneous estimate {expected}, got {hours}"
            );

            let mut blocked = base_ctx(&env);
            blocked.observed_charge_derate = Some(0.0);
            blocked.pack_preconditioning = pack_preconditioning;
            blocked.pack_temp_c = Some(-20.0);
            blocked.home_plugged_in = true;
            let hours = needed_charge_hours_to_target(0.9, 0.9, &blocked).unwrap();
            assert!(
                hours.is_infinite() && hours.is_sign_positive(),
                "{name}: a zero derate without a usable heater means charging is impossible \
                 right now, got {hours}"
            );
        }
    }

    /// A heater-enabled pack at a zero or near-zero observed derate is
    /// bounded by the supply-aware two-term estimate, not the `1/derate`
    /// singularity. The hold term keys on the threshold derate, so a
    /// vanishing instantaneous derate does not blow up the estimate.
    #[test]
    fn heater_enabled_zero_and_near_zero_derates_return_the_bounded_two_term_hours() {
        let env = TestEnvBuilder::new().outdoor_temp(-20.0).build();
        let cap = capability();
        let energy_j = (0.9 - 0.2) * 216_000_000.0;
        let expected_raw = two_term_hours(energy_j, 7200.0, cap, -20.0, -20.0);
        let expected = round_up(expected_raw, 1.0);
        assert!(
            expected.is_finite() && expected > 0.0,
            "precondition: the analytical two-term estimate must be finite and positive, \
             got {expected}"
        );
        // Hand-derived anchor for the canonical scenario (net heat 2847.5 W,
        // preheat 1.1706 h, hold 12.9630 h, rounded to 14.15 h), independent
        // of the `two_term_hours` helper.
        assert!(
            (expected - 14.15).abs() < 1e-9,
            "precondition: the canonical analytical estimate is the hand-derived 14.15 h, \
             got {expected}"
        );

        for derate in [0.0, 1e-5, 0.25] {
            let mut ctx = base_ctx(&env);
            ctx.observed_charge_derate = Some(derate);
            ctx.pack_preconditioning = Some(cap);
            ctx.pack_temp_c = Some(-20.0);
            ctx.home_plugged_in = true;
            let hours = needed_charge_hours_to_target(0.9, 0.9, &ctx).unwrap();
            assert!(
                (hours - expected).abs() < 1e-9,
                "derate {derate}: the preconditioning estimate must be the analytical \
                 two-term {expected} h, got {hours} (the instantaneous 1/derate bound leaked \
                 in)"
            );
        }
    }

    /// The heater is capped by the AC charger headroom left after the
    /// hold-temperature charge leg: an L1 1.44 kW circuit cannot feed the
    /// full 5 kW nameplate heater and charge at once, so the estimate uses
    /// the capped net rate rather than assuming nameplate heater power.
    #[test]
    fn l1_charger_headroom_caps_the_heater_power() {
        let env = TestEnvBuilder::new().outdoor_temp(-20.0).build();
        let cap = capability();
        let energy_j = (0.9 - 0.2) * 216_000_000.0;
        let expected_raw = two_term_hours(energy_j, 1440.0, cap, -20.0, -20.0);
        let expected = round_up(expected_raw, 1.0);
        // The cap binds: 0.9 * (1440 - 720) = 648 W DC, well below the
        // 5 kW nameplate.
        assert!(
            cap.charging_efficiency * (1440.0 - 1440.0 * cap.charge_derate_at_threshold) < 1000.0,
            "precondition: the L1 headroom must bind below the nameplate heater"
        );

        let mut ctx = base_ctx(&env);
        ctx.max_charge_w = 1440.0;
        ctx.observed_charge_derate = Some(0.0);
        ctx.pack_preconditioning = Some(cap);
        ctx.pack_temp_c = Some(-20.0);
        ctx.home_plugged_in = true;
        let hours = needed_charge_hours_to_target(0.9, 0.9, &ctx).unwrap();
        assert!(
            (hours - expected).abs() < 1e-9,
            "the L1 estimate must use the charger-headroom-capped heater ({expected} h), \
             got {hours}; the uncapped 5 kW nameplate heater would give a shorter estimate"
        );
    }

    /// Every unmet precondition falls back verbatim to the instantaneous
    /// bound: unplugged, de-energized bus, no pack-temperature reading, a
    /// heater threshold at or below the plating cutoff, and deep cold where
    /// ambient loss outruns the capped heater. At a zero derate each reads
    /// as charging impossible right now (+inf), never as a fabricated
    /// finite promise.
    #[test]
    fn unmet_preconditions_fall_back_to_the_instantaneous_bound() {
        let cap = capability();

        type Disturbance = fn(&mut DecisionContext);
        let cases: Vec<(&str, bool, Disturbance)> = vec![
            ("unplugged", false, |ctx| ctx.home_plugged_in = false),
            ("de-energized bus", true, |_ctx| {}),
            ("missing pack temperature", false, |ctx| {
                ctx.pack_temp_c = None
            }),
            ("threshold at the plating cutoff", false, |ctx| {
                if let Some(c) = ctx.pack_preconditioning.as_mut() {
                    c.charge_derate_at_threshold = 0.0;
                }
            }),
            ("ambient loss outruns the capped heater", false, |ctx| {
                if let Some(c) = ctx.pack_preconditioning.as_mut() {
                    c.heater_power_w = 100.0;
                }
            }),
        ];

        for (name, de_energize, disturb) in cases {
            let mut env = TestEnvBuilder::new().outdoor_temp(-20.0).build();
            if de_energize {
                env.grid.voltage_pu = 0.0;
                env.grid.island_bus_voltage_pu = None;
            }
            let mut ctx = base_ctx(&env);
            ctx.observed_charge_derate = Some(0.0);
            ctx.pack_preconditioning = Some(cap);
            ctx.pack_temp_c = Some(-20.0);
            ctx.home_plugged_in = true;
            disturb(&mut ctx);
            let hours = needed_charge_hours_to_target(0.9, 0.9, &ctx).unwrap();
            assert!(
                hours.is_infinite() && hours.is_sign_positive(),
                "{name}: an unmet precondition must fall back to the instantaneous bound \
                 (+inf at zero derate), got {hours}"
            );
        }
    }

    /// With the capability present but the pack already at or above the
    /// heater threshold, the preheat term is zero and the estimate is the
    /// hold-charge time alone.
    #[test]
    fn pack_at_threshold_skips_the_preheat_term() {
        let env = TestEnvBuilder::new().outdoor_temp(-20.0).build();
        let cap = capability();
        let energy_j = (0.9 - 0.2) * 216_000_000.0;
        let expected = round_up(two_term_hours(energy_j, 7200.0, cap, 5.0, -20.0), 1.0);

        let mut ctx = base_ctx(&env);
        ctx.observed_charge_derate = Some(0.0);
        ctx.pack_preconditioning = Some(cap);
        ctx.pack_temp_c = Some(5.0);
        ctx.home_plugged_in = true;
        let hours = needed_charge_hours_to_target(0.9, 0.9, &ctx).unwrap();
        assert!(
            (hours - expected).abs() < 1e-9,
            "a pack already at the threshold needs only the hold-charge time {expected}, \
             got {hours}"
        );
    }
}
