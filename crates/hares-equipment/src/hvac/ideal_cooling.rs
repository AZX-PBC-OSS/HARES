//! Piecewise-analytical net-sensible inversion for ideal DX cooling.
//!
//! `ControlSignal::IdealCapacity` carries a signed post-DSE served-zone
//! **net sensible** demand (`< 0` cooling). A DX cooling stage's pre-DSE
//! served-zone net sensible delivery is
//!
//! ```text
//! D(T, s, E, H) = s * max(T - E, 0) + min(T, E) - H
//! ```
//!
//! where `T` is post-startup pre-economizer total coil capacity, `s` is the
//! coil sensible heat ratio, `E` is the full-on economizer credit, and `H`
//! is blower plus outdoor-air fan shaft heat. `D` is kept signed: a stage
//! whose fan heat exceeds its coil sensible cooling has a negative endpoint
//! and must not be clamped away before bracketing.
//!
//! The module solves the exact inverse of `D` on each linear or quadratic
//! piece for cycling, variable-speed, and discrete multi-stage ideal control.
//! All storage is caller-owned stack slices; no step allocates.

use libm::sqrt;

const LINEAR_EPSILON: f64 = 1e-18;
const ROOT_TOLERANCE: f64 = 1e-12;

/// One full-on DX cooling stage's operating data at the current conditions.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct IdealCoolingStage {
    /// Curve-corrected full-on total capacity `C_k` [W].
    pub capacity_w: f64,
    /// Full-on coil sensible heat ratio `s_k` [-].
    pub shr: f64,
    /// Full-on blower shaft power `h_k` [W] from the cubic affinity law.
    pub blower_fan_w: f64,
}

/// The ideal-capacity control family whose inverse is being solved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdealCoolingMode {
    /// Single-speed unit: `T(p) = min(m * C * p, C * c)`.
    SingleSpeed,
    /// Continuous variable-speed unit: `T(p) = m * min(C_0 * p, C_top * c)`
    /// below Stage 0, then direct bracket interpolation.
    VariableSpeed,
    /// Discrete multi-stage unit: below Stage 0 uses the same inside-startup
    /// cycling cap as variable-speed, above Stage 0 a piecewise quadratic
    /// bracket inversion.
    Discrete,
}

/// Inputs to the ideal cooling inversion, borrowed from caller stack storage.
pub(super) struct IdealCoolingInputs<'a> {
    pub stages: &'a [IdealCoolingStage],
    pub mode: IdealCoolingMode,
    /// Positive pre-DSE net-sensible request [W]. Non-positive or non-finite
    /// values hold the coil off while still computing the reachable ceiling.
    pub request_w: f64,
    /// Previewed startup capacity multiplier `m` [0, 1].
    pub startup_multiplier: f64,
    /// Full-on economizer free-cooling credit `e` [W].
    pub economizer_credit_w: f64,
    /// Full-on outdoor-air fan power [W], in addition to stage blower power.
    pub oa_fan_power_w: f64,
    /// External capacity limit `c` in `[0, 1]`.
    pub max_capacity_fraction: f64,
}

/// The selected ideal operating point.
#[derive(Clone, Copy, Debug)]
pub(super) struct IdealCoolingSolution {
    pub speed_index: usize,
    /// Bracket weight in `[0, 1]` between `speed_index` and the next stage.
    pub speed_frac: f64,
    /// Part-load ratio / compressor runtime command; the step's blower and
    /// outdoor-air damper follow this duty.
    pub part_load_ratio: f64,
    /// Pre-startup total coil capacity `T / m` (clamped to the ceiling).
    pub total_before_startup_w: f64,
    /// Full-on blower power of the selected stage or bracket [W].
    pub blower_full_on_w: f64,
    /// Delivered pre-DSE net sensible cooling at this operating point [W].
    pub net_sensible_w: f64,
}

/// Solver outcome: the selected solution when a positive request is
/// deliverable, and the maximum positive net sensible reachable at the
/// current conditions (also populated for preview calls with no request).
#[derive(Clone, Copy, Debug)]
pub(super) struct IdealCoolingOutcome {
    pub solution: Option<IdealCoolingSolution>,
    pub max_net_sensible_w: f64,
}

/// Signed net-sensible delivery function `D(T, s, E, H)`.
#[inline]
#[must_use]
pub(super) fn delivery_w(
    total_capacity_w: f64,
    shr: f64,
    economizer_credit_w: f64,
    fan_heat_w: f64,
) -> f64 {
    let total = total_capacity_w.max(0.0);
    let shr = shr.clamp(0.0, 1.0);
    let credit = economizer_credit_w.max(0.0);
    shr * (total - credit).max(0.0) + total.min(credit) - fan_heat_w
}

/// Solve the ideal cooling inverse for the supplied ladder and request.
#[must_use]
pub(super) fn solve_ideal_cooling(inputs: &IdealCoolingInputs<'_>) -> IdealCoolingOutcome {
    let stages = inputs.stages;
    if stages.is_empty()
        || !inputs.max_capacity_fraction.is_finite()
        || inputs.max_capacity_fraction < 0.0
        || !inputs.economizer_credit_w.is_finite()
        || !inputs.oa_fan_power_w.is_finite()
        || !inputs.startup_multiplier.is_finite()
        || inputs.startup_multiplier < 0.0
    {
        return IdealCoolingOutcome {
            solution: None,
            max_net_sensible_w: 0.0,
        };
    }
    if stages.iter().any(|stage| {
        !stage.capacity_w.is_finite()
            || stage.capacity_w < 0.0
            || !stage.shr.is_finite()
            || !stage.blower_fan_w.is_finite()
            || stage.blower_fan_w < 0.0
    }) {
        return IdealCoolingOutcome {
            solution: None,
            max_net_sensible_w: 0.0,
        };
    }

    let request_w = if inputs.request_w.is_finite() && inputs.request_w > 0.0 {
        Some(inputs.request_w)
    } else {
        None
    };
    // Per-stage curves can clamp any stage to zero at the current
    // conditions. The ladder-wide ceiling must not let a zero or degraded
    // top stage hide capacity that remains reachable on a lower stage.
    let ladder_max_capacity_w = stages
        .iter()
        .map(|stage| stage.capacity_w)
        .fold(0.0_f64, f64::max);
    let cap_pre_startup = ladder_max_capacity_w * inputs.max_capacity_fraction;

    match inputs.mode {
        IdealCoolingMode::SingleSpeed => {
            let stage = stages[0];
            let cap_ceiling = stage.capacity_w * inputs.max_capacity_fraction;
            let cycle = solve_cycling(stage, inputs, cap_ceiling, request_w);
            IdealCoolingOutcome {
                solution: cycle.solution,
                max_net_sensible_w: cycle.max_net_sensible_w,
            }
        }
        IdealCoolingMode::VariableSpeed => {
            let stage0 = stages[0];
            let cycle_ceiling = inputs.startup_multiplier * cap_pre_startup;
            let cycle = solve_cycling(stage0, inputs, cycle_ceiling, request_w);
            let mut max_net = cycle.max_net_sensible_w;
            let mut saturated_best = cycle
                .solution
                .filter(|solution| solution.net_sensible_w > 0.0);

            if stages.len() > 1 {
                let mut best_bracket_max: Option<(f64, f64, usize)> = None;
                for lo in 0..stages.len() - 1 {
                    let bracket = (stages[lo], stages[lo + 1]);
                    let (bracket_max, f_at_max) =
                        variable_bracket_max_net(bracket, cap_pre_startup, inputs);
                    if bracket_max > max_net {
                        max_net = bracket_max;
                    }
                    if bracket_max > 0.0
                        && best_bracket_max.is_none_or(|(best, _, _)| bracket_max > best)
                    {
                        best_bracket_max = Some((bracket_max, f_at_max, lo));
                    }
                }

                if let Some(request_w) = request_w {
                    if cycle.solution.is_some_and(|solution| {
                        solution.net_sensible_w + tolerance(request_w) >= request_w
                    }) {
                        let solution = cycle.solution;
                        return IdealCoolingOutcome {
                            solution,
                            max_net_sensible_w: max_net.max(0.0),
                        };
                    }
                    // Scan brackets from the lowest stage upward and return
                    // the first exact root of the piecewise delivery equation
                    // N(f) = request, with T(f) = startup * min(b(f), cap).
                    // A bracket can cross the request twice (non-monotonic),
                    // and the ascending piece and root scans keep the
                    // lowest-stage crossing.
                    for lo in 0..stages.len() - 1 {
                        let bracket = (stages[lo], stages[lo + 1]);
                        if let Some(frac) = solve_variable_delivery_bracket(
                            bracket,
                            cap_pre_startup,
                            inputs,
                            request_w,
                        ) {
                            let solution = variable_solution(
                                bracket,
                                lo,
                                lo + 1,
                                frac,
                                inputs,
                                cap_pre_startup,
                            );
                            return IdealCoolingOutcome {
                                solution: Some(solution),
                                max_net_sensible_w: max_net.max(0.0),
                            };
                        }
                    }
                    // Saturation at the highest reachable point on any bracket.
                    if let Some((bracket_max, f_at_max, lo)) = best_bracket_max
                        && saved_better(bracket_max, saturated_best)
                    {
                        saturated_best = Some(variable_solution(
                            (stages[lo], stages[lo + 1]),
                            lo,
                            lo + 1,
                            f_at_max,
                            inputs,
                            cap_pre_startup,
                        ));
                    }
                }
            }
            IdealCoolingOutcome {
                solution: if request_w.is_some() {
                    saturated_best
                } else {
                    None
                },
                max_net_sensible_w: max_net.max(0.0),
            }
        }
        IdealCoolingMode::Discrete => {
            let stage0 = stages[0];
            let cycle_ceiling = inputs.startup_multiplier * cap_pre_startup;
            let cycle = solve_cycling(stage0, inputs, cycle_ceiling, request_w);
            let mut max_net = cycle.max_net_sensible_w;
            let mut saturated_best = cycle
                .solution
                .filter(|solution| solution.net_sensible_w > 0.0);

            if stages.len() > 1 {
                let mut best_bracket_max: Option<(f64, f64, usize)> = None;
                for lo in 0..stages.len() - 1 {
                    let bracket = (stages[lo], stages[lo + 1]);
                    let (bracket_max, f_at_max) = bracket_max_net(
                        bracket,
                        cap_pre_startup,
                        inputs,
                        inputs.economizer_credit_w,
                    );
                    if bracket_max > max_net {
                        max_net = bracket_max;
                    }
                    if bracket_max > 0.0
                        && best_bracket_max.is_none_or(|(best, _, _)| bracket_max > best)
                    {
                        best_bracket_max = Some((bracket_max, f_at_max, lo));
                    }
                }
                if let Some(request_w) = request_w
                    && cycle.solution.is_some_and(|solution| {
                        solution.net_sensible_w + tolerance(request_w) >= request_w
                    })
                {
                    let solution = cycle.solution;
                    return IdealCoolingOutcome {
                        solution,
                        max_net_sensible_w: max_net.max(0.0),
                    };
                }
                if let Some(request_w) = request_w {
                    for lo in 0..stages.len() - 1 {
                        let bracket = (stages[lo], stages[lo + 1]);
                        if let Some(frac) = solve_discrete_bracket(
                            bracket,
                            cap_pre_startup,
                            inputs,
                            inputs.economizer_credit_w,
                            request_w,
                        ) {
                            let solution = discrete_solution(
                                bracket,
                                lo,
                                lo + 1,
                                frac,
                                inputs,
                                cap_pre_startup,
                            );
                            return IdealCoolingOutcome {
                                solution: Some(solution),
                                max_net_sensible_w: max_net.max(0.0),
                            };
                        }
                    }
                    if let Some((bracket_max, f_at_max, lo)) = best_bracket_max
                        && saved_better(bracket_max, saturated_best)
                    {
                        let bracket = (stages[lo], stages[lo + 1]);
                        saturated_best = Some(discrete_solution(
                            bracket,
                            lo,
                            lo + 1,
                            f_at_max,
                            inputs,
                            cap_pre_startup,
                        ));
                    }
                }
            }
            IdealCoolingOutcome {
                solution: if request_w.is_some() {
                    saturated_best
                } else {
                    None
                },
                max_net_sensible_w: max_net.max(0.0),
            }
        }
    }
}

fn tolerance(request_w: f64) -> f64 {
    1e-9 * request_w.max(1.0)
}

fn saved_better(candidate_net_w: f64, current: Option<IdealCoolingSolution>) -> bool {
    match current {
        Some(current) => candidate_net_w > current.net_sensible_w + 1e-9,
        None => candidate_net_w > 0.0,
    }
}

#[derive(Clone, Copy, Debug)]
struct CyclingOutcome {
    solution: Option<IdealCoolingSolution>,
    max_net_sensible_w: f64,
}

fn solve_cycling(
    stage: IdealCoolingStage,
    inputs: &IdealCoolingInputs<'_>,
    cap_ceiling_w: f64,
    request_w: Option<f64>,
) -> CyclingOutcome {
    let startup = inputs.startup_multiplier;
    let capacity_slope = startup * stage.capacity_w;
    let capacity_ceiling = cap_ceiling_w.max(0.0);
    let shr = stage.shr.clamp(0.0, 1.0);
    let fan_slope = stage.blower_fan_w + inputs.oa_fan_power_w;
    let econ_slope = inputs.economizer_credit_w;

    let delivery_at = |p: f64| -> f64 {
        let total = (capacity_slope * p).min(capacity_ceiling).max(0.0);
        delivery_w(total, shr, econ_slope * p, fan_slope * p)
    };

    let mut points = [0.0_f64; 4];
    let mut count = 2;
    points[0] = 0.0;
    points[1] = 1.0;
    if capacity_slope > 0.0 {
        let cap_crossing = capacity_ceiling / capacity_slope;
        if cap_crossing.is_finite() && cap_crossing > 0.0 && cap_crossing < 1.0 {
            points[count] = cap_crossing;
            count += 1;
        }
    }
    if econ_slope > 0.0 && capacity_ceiling > 0.0 {
        let econ_crossing = capacity_ceiling / econ_slope;
        if econ_crossing.is_finite() && econ_crossing > 0.0 && econ_crossing < 1.0 {
            points[count] = econ_crossing;
            count += 1;
        }
    }
    let (points, count) = sorted_unique(&mut points[..count]);

    let mut max_net = f64::NEG_INFINITY;
    let mut p_at_max = 0.0_f64;
    for &p in &points[..count] {
        let value = delivery_at(p);
        if value > max_net + ROOT_TOLERANCE {
            max_net = value;
            p_at_max = p;
        }
    }
    let max_net = if max_net.is_finite() && max_net > 0.0 {
        max_net
    } else {
        0.0
    };
    if max_net <= 0.0 {
        return CyclingOutcome {
            solution: None,
            max_net_sensible_w: 0.0,
        };
    }
    let Some(request_w) = request_w else {
        return CyclingOutcome {
            solution: None,
            max_net_sensible_w: max_net,
        };
    };

    let tol = tolerance(request_w);
    let mut selected_p = None;
    if request_w <= max_net + tol {
        for pair in points[..count].windows(2) {
            let lo = pair[0];
            let hi = pair[1];
            if hi <= lo {
                continue;
            }
            let mid = 0.5 * (lo + hi);
            let (total_slope, total_const) = if capacity_slope * mid < capacity_ceiling {
                (capacity_slope, 0.0)
            } else {
                (0.0, capacity_ceiling.max(0.0))
            };
            let total_mid = (capacity_slope * mid).min(capacity_ceiling).max(0.0);
            let (slope, intercept) = if total_mid >= econ_slope * mid {
                (
                    shr * total_slope + (1.0 - shr) * econ_slope - fan_slope,
                    shr * total_const,
                )
            } else {
                (total_slope - fan_slope, total_const)
            };
            if slope.abs() <= LINEAR_EPSILON {
                if (intercept - request_w).abs() <= tol {
                    selected_p = Some(lo);
                    break;
                }
                continue;
            }
            let p = (request_w - intercept) / slope;
            if p.is_finite() && p >= lo - ROOT_TOLERANCE && p <= hi + ROOT_TOLERANCE {
                let candidate = p.clamp(lo, hi);
                if (delivery_at(candidate) - request_w).abs() <= 1e-6 * request_w.max(1.0) {
                    selected_p = Some(candidate);
                    break;
                }
            }
        }
    }
    let p = selected_p.unwrap_or(p_at_max).clamp(0.0, 1.0);
    let total = (capacity_slope * p).min(capacity_ceiling).max(0.0);
    let net = delivery_at(p);
    let solution = IdealCoolingSolution {
        speed_index: 0,
        speed_frac: 0.0,
        part_load_ratio: p,
        total_before_startup_w: if startup > 0.0 { total / startup } else { 0.0 },
        blower_full_on_w: stage.blower_fan_w,
        net_sensible_w: net,
    };
    CyclingOutcome {
        solution: Some(solution),
        max_net_sensible_w: max_net,
    }
}

fn sorted_unique(points: &mut [f64]) -> ([f64; 4], usize) {
    points.sort_unstable_by(f64::total_cmp);
    let mut unique = [0.0_f64; 4];
    let mut count = 0usize;
    for &value in points.iter() {
        if count == 0 || (value - unique[count - 1]).abs() > ROOT_TOLERANCE {
            unique[count] = value;
            count += 1;
        }
    }
    (unique, count)
}

fn variable_delivery(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    startup: f64,
    econ: f64,
    oa_fan: f64,
    frac: f64,
) -> f64 {
    let (low, high) = bracket;
    let b = (1.0 - frac) * low.capacity_w + frac * high.capacity_w;
    let shr = (1.0 - frac) * low.shr + frac * high.shr;
    let fan = (1.0 - frac) * low.blower_fan_w + frac * high.blower_fan_w + oa_fan;
    let total = startup * b.min(cap_pre_startup).max(0.0);
    delivery_w(total, shr, econ, fan)
}

fn variable_solution(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    lo: usize,
    hi: usize,
    frac: f64,
    inputs: &IdealCoolingInputs<'_>,
    cap_pre_startup: f64,
) -> IdealCoolingSolution {
    let (low, high) = bracket;
    let f = frac.clamp(0.0, 1.0);
    let blower_full = (1.0 - f) * low.blower_fan_w + f * high.blower_fan_w;
    let net = variable_delivery(
        bracket,
        cap_pre_startup,
        inputs.startup_multiplier,
        inputs.economizer_credit_w,
        inputs.oa_fan_power_w,
        f,
    );
    let b = (1.0 - f) * low.capacity_w + f * high.capacity_w;
    let total_before_startup = b.min(cap_pre_startup).max(0.0);
    let (speed_index, speed_frac) = canonicalize_bracket(lo, hi, f);
    IdealCoolingSolution {
        speed_index,
        speed_frac,
        part_load_ratio: 1.0,
        total_before_startup_w: total_before_startup,
        blower_full_on_w: blower_full,
        net_sensible_w: net,
    }
}

/// Maximum net sensible delivery on one continuous variable-speed bracket.
/// Delivery is linear on free-cooling and capped pieces and quadratic on an
/// uncapped DX+economizer piece, so endpoints, branch crossings, and the
/// quadratic's stationary point are the only possible maxima.
fn variable_bracket_max_net(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
) -> (f64, f64) {
    let (low, high) = bracket;
    let b0 = low.capacity_w;
    let b1 = high.capacity_w - low.capacity_w;
    let s0 = low.shr;
    let s1 = high.shr - low.shr;
    let h_slope = high.blower_fan_w - low.blower_fan_w;
    let startup = inputs.startup_multiplier;
    let econ = inputs.economizer_credit_w;
    let (points, count) = bracket_breakpoints(bracket, cap_pre_startup, startup, econ);

    let evaluate = |frac: f64| {
        variable_delivery(
            bracket,
            cap_pre_startup,
            startup,
            econ,
            inputs.oa_fan_power_w,
            frac.clamp(0.0, 1.0),
        )
    };
    let mut best = f64::NEG_INFINITY;
    let mut best_f = 0.0_f64;
    let consider = |frac: f64, best: &mut f64, best_f: &mut f64| {
        let value = evaluate(frac);
        if value > *best + ROOT_TOLERANCE {
            *best = value;
            *best_f = frac;
        }
    };

    for &point in points.iter().take(count) {
        consider(point, &mut best, &mut best_f);
    }
    for pair in points[..count].windows(2) {
        let lo = pair[0];
        let hi = pair[1];
        if hi <= lo {
            continue;
        }
        let mid = 0.5 * (lo + hi);
        let b_mid = b0 + b1 * mid;
        let total_mid = startup * b_mid.min(cap_pre_startup).max(0.0);
        if total_mid <= econ || b_mid > cap_pre_startup {
            // Free-cooling and capped pieces are linear.
            continue;
        }
        let t0 = startup * b0;
        let t1 = startup * b1;
        let quadratic = s1 * t1;
        if quadratic.abs() <= LINEAR_EPSILON {
            continue;
        }
        let linear = s1 * (t0 - econ) + s0 * t1 - h_slope;
        let frac = -linear / (2.0 * quadratic);
        if frac.is_finite() && frac > lo && frac < hi {
            consider(frac, &mut best, &mut best_f);
        }
    }
    if best.is_finite() && best > 0.0 {
        (best, best_f)
    } else {
        (0.0, 0.0)
    }
}

/// Solve `N(f) = request` on one variable-speed bracket when the signed
/// endpoints do not select a closing bracket. Each free-cooling or capped
/// piece is linear; each uncapped DX+economizer piece is quadratic.
fn solve_variable_delivery_bracket(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
    request_w: f64,
) -> Option<f64> {
    let (low, high) = bracket;
    let b0 = low.capacity_w;
    let b1 = high.capacity_w - low.capacity_w;
    let s0 = low.shr;
    let s1 = high.shr - low.shr;
    let h0 = low.blower_fan_w + inputs.oa_fan_power_w;
    let h1 = high.blower_fan_w - low.blower_fan_w;
    let startup = inputs.startup_multiplier;
    let econ = inputs.economizer_credit_w;
    let (points, count) = bracket_breakpoints(bracket, cap_pre_startup, startup, econ);
    let tol = tolerance(request_w);

    for pair in points[..count].windows(2) {
        let lo = pair[0];
        let hi = pair[1];
        if hi <= lo {
            continue;
        }
        let mid = 0.5 * (lo + hi);
        let b_mid = b0 + b1 * mid;
        let u_is_b = b_mid <= cap_pre_startup;
        let (u0, u1) = if u_is_b {
            (b0, b1)
        } else {
            (cap_pre_startup, 0.0)
        };
        let t0 = startup * u0;
        let t1 = startup * u1;
        let total_mid = startup * b_mid.min(cap_pre_startup).max(0.0);

        if total_mid <= econ {
            if let Some(frac) = linear_root_in(t1 - h1, t0 - h0, request_w, lo, hi)
                && variable_root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol)
            {
                return Some(frac);
            }
            continue;
        }
        if !u_is_b {
            let slope = s1 * (t0 - econ) - h1;
            let intercept = s0 * (t0 - econ) + econ - h0;
            if let Some(frac) = linear_root_in(slope, intercept, request_w, lo, hi)
                && variable_root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol)
            {
                return Some(frac);
            }
            continue;
        }

        let a2 = s1 * t1;
        let a1 = s1 * (t0 - econ) + s0 * t1 - h1;
        let const_term = s0 * (t0 - econ) + econ - h0;
        if a2.abs() <= LINEAR_EPSILON {
            if let Some(frac) = linear_root_in(a1, const_term, request_w, lo, hi)
                && variable_root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol)
            {
                return Some(frac);
            }
            continue;
        }
        let a0 = const_term - request_w;
        let (roots, root_count) = quadratic_roots(a2, a1, a0);
        for root in roots[..root_count].iter().copied() {
            if root < lo - ROOT_TOLERANCE || root > hi + ROOT_TOLERANCE {
                continue;
            }
            let frac = root.clamp(lo, hi);
            if variable_root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol) {
                return Some(frac);
            }
        }
    }
    None
}

fn variable_root_is_physical(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
    frac: f64,
    request_w: f64,
    tol: f64,
) -> bool {
    let net = variable_delivery(
        bracket,
        cap_pre_startup,
        inputs.startup_multiplier,
        inputs.economizer_credit_w,
        inputs.oa_fan_power_w,
        frac,
    );
    net.is_finite() && (net - request_w).abs() <= 1e-6 * request_w.max(1.0) + tol
}

fn canonicalize_bracket(lo: usize, hi: usize, frac: f64) -> (usize, f64) {
    if frac >= 1.0 - ROOT_TOLERANCE {
        (hi, 0.0)
    } else if frac <= ROOT_TOLERANCE {
        (lo, 0.0)
    } else {
        (lo, frac)
    }
}

fn discrete_solution(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    lo: usize,
    hi: usize,
    frac: f64,
    inputs: &IdealCoolingInputs<'_>,
    cap_pre_startup: f64,
) -> IdealCoolingSolution {
    let (low, high) = bracket;
    let f = frac.clamp(0.0, 1.0);
    let blender = (1.0 - f) * low.blower_fan_w + f * high.blower_fan_w;
    let net = bracket_delivery(
        bracket,
        cap_pre_startup,
        inputs.startup_multiplier,
        inputs.economizer_credit_w,
        inputs.oa_fan_power_w,
        f,
    );
    let b = (1.0 - f) * low.capacity_w + f * high.capacity_w;
    let u = b.min(cap_pre_startup).max(0.0);
    let total_actual = inputs.startup_multiplier * u;
    let (speed_index, speed_frac) = canonicalize_bracket(lo, hi, f);
    IdealCoolingSolution {
        speed_index,
        speed_frac,
        part_load_ratio: 1.0,
        total_before_startup_w: if inputs.startup_multiplier > 0.0 {
            total_actual / inputs.startup_multiplier
        } else {
            0.0
        },
        blower_full_on_w: blender,
        net_sensible_w: net,
    }
}

fn bracket_delivery(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    startup: f64,
    econ: f64,
    oa_fan: f64,
    frac: f64,
) -> f64 {
    let (low, high) = bracket;
    let b = (1.0 - frac) * low.capacity_w + frac * high.capacity_w;
    let h = (1.0 - frac) * low.blower_fan_w + frac * high.blower_fan_w + oa_fan;
    if b <= 0.0 {
        return -h;
    }
    let sensible_ext = (1.0 - frac) * low.shr * low.capacity_w + frac * high.shr * high.capacity_w;
    let shr = sensible_ext / b;
    let total = startup * b.min(cap_pre_startup).max(0.0);
    delivery_w(total, shr, econ, h)
}

fn bracket_breakpoints(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    startup: f64,
    econ: f64,
) -> ([f64; 4], usize) {
    let (low, high) = bracket;
    let b0 = low.capacity_w;
    let b1 = high.capacity_w - low.capacity_w;
    let mut points = [0.0_f64; 4];
    let mut count = 2;
    points[0] = 0.0;
    points[1] = 1.0;
    if b1.abs() > LINEAR_EPSILON {
        let cap_crossing = (cap_pre_startup - b0) / b1;
        if cap_crossing.is_finite() && cap_crossing > 0.0 && cap_crossing < 1.0 {
            points[count] = cap_crossing;
            count += 1;
        }
    }
    let t1 = startup * b1;
    let t0 = startup * b0;
    if t1.abs() > LINEAR_EPSILON {
        let econ_crossing = (econ - t0) / t1;
        if econ_crossing.is_finite() && econ_crossing > 0.0 && econ_crossing < 1.0 {
            points[count] = econ_crossing;
            count += 1;
        }
    }
    let (unique, unique_count) = sorted_unique(&mut points[..count]);
    (unique, unique_count)
}

fn solve_discrete_bracket(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
    econ: f64,
    request_w: f64,
) -> Option<f64> {
    let (low, high) = bracket;
    let b0 = low.capacity_w;
    let b1 = high.capacity_w - low.capacity_w;
    let s0 = low.shr * low.capacity_w;
    let s1 = high.shr * high.capacity_w - s0;
    let h_slope = high.blower_fan_w - low.blower_fan_w;
    let h0 = low.blower_fan_w + inputs.oa_fan_power_w;
    let startup = inputs.startup_multiplier;
    let (points, count) = bracket_breakpoints(bracket, cap_pre_startup, startup, econ);
    let tol = tolerance(request_w);

    for pair in points[..count].windows(2) {
        let lo = pair[0];
        let hi = pair[1];
        if hi <= lo {
            continue;
        }
        let mid = 0.5 * (lo + hi);
        let b_mid = b0 + b1 * mid;
        let u_is_b = b_mid <= cap_pre_startup;
        let (u1, u0) = if u_is_b {
            (b1, b0)
        } else {
            (0.0, cap_pre_startup)
        };
        let t1 = startup * u1;
        let t0 = startup * u0;
        let total_mid = startup * (b_mid.min(cap_pre_startup)).max(0.0);
        let free_branch = total_mid <= econ;

        if free_branch || (econ == 0.0 && u_is_b) {
            let (n_slope, n_const) = if free_branch {
                (t1 - h_slope, t0 - h0)
            } else {
                (startup * s1 - h_slope, startup * s0 - h0)
            };
            if let Some(frac) = linear_root_in(n_slope, n_const, request_w, lo, hi)
                && root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol)
            {
                return Some(frac);
            }
            continue;
        }

        let q1 = -h_slope;
        let q0 = econ - h0 - request_w;
        let a2 = s1 * t1 + q1 * b1;
        let a1 = s1 * (t0 - econ) + s0 * t1 + q1 * b0 + q0 * b1;
        let a0 = s0 * (t0 - econ) + q0 * b0;
        let (roots, root_count) = quadratic_roots(a2, a1, a0);
        for root in roots[..root_count].iter().copied() {
            if root < lo - ROOT_TOLERANCE || root > hi + ROOT_TOLERANCE {
                continue;
            }
            let frac = root.clamp(lo, hi);
            let b_at = b0 + b1 * frac;
            if b_at <= 0.0 {
                continue;
            }
            if root_is_physical(bracket, cap_pre_startup, inputs, frac, request_w, tol) {
                return Some(frac);
            }
        }
    }
    None
}

fn root_is_physical(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
    frac: f64,
    request_w: f64,
    tol: f64,
) -> bool {
    let net = bracket_delivery(
        bracket,
        cap_pre_startup,
        inputs.startup_multiplier,
        inputs.economizer_credit_w,
        inputs.oa_fan_power_w,
        frac,
    );
    net.is_finite() && (net - request_w).abs() <= 1e-6 * request_w.max(1.0) + tol
}

fn linear_root_in(slope: f64, intercept: f64, target: f64, lo: f64, hi: f64) -> Option<f64> {
    if slope.abs() <= LINEAR_EPSILON {
        return ((intercept - target).abs() <= tolerance(target)).then_some(lo);
    }
    let root = (target - intercept) / slope;
    (root.is_finite() && root >= lo - ROOT_TOLERANCE && root <= hi + ROOT_TOLERANCE)
        .then_some(root.clamp(lo, hi))
}

fn quadratic_roots(a2: f64, a1: f64, a0: f64) -> ([f64; 2], usize) {
    let mut roots = [0.0_f64; 2];
    if !a2.is_finite() || !a1.is_finite() || !a0.is_finite() {
        return (roots, 0);
    }
    if a2.abs() <= LINEAR_EPSILON {
        if a1.abs() <= LINEAR_EPSILON {
            return (roots, 0);
        }
        let root = -a0 / a1;
        if root.is_finite() {
            roots[0] = root;
            return (roots, 1);
        }
        return (roots, 0);
    }
    let discriminant = a1 * a1 - 4.0 * a2 * a0;
    let scale = a1 * a1 + (4.0 * a2 * a0).abs();
    if discriminant < 0.0 && discriminant > -1e-12 * scale.max(1.0) {
        // Allow a tiny negative roundoff at a double root.
        let root = -a1 / (2.0 * a2);
        if root.is_finite() {
            roots[0] = root;
            return (roots, 1);
        }
        return (roots, 0);
    }
    if discriminant < 0.0 {
        return (roots, 0);
    }
    let sq = sqrt(discriminant);
    let q = -0.5 * (a1 + if a1 >= 0.0 { sq } else { -sq });
    let mut count = 0usize;
    if q != 0.0 {
        let r1 = q / a2;
        let r2 = a0 / q;
        if r1.is_finite() {
            roots[count] = r1;
            count += 1;
        }
        if r2.is_finite() && (count == 0 || (r2 - roots[0]).abs() > ROOT_TOLERANCE) {
            roots[count] = r2;
            count += 1;
        }
    } else {
        let root = -a1 / (2.0 * a2);
        if root.is_finite() {
            roots[0] = root;
            count = 1;
        }
    }
    if count == 2 && roots[1] < roots[0] {
        roots.swap(0, 1);
    }
    (roots, count)
}

fn bracket_max_net(
    bracket: (IdealCoolingStage, IdealCoolingStage),
    cap_pre_startup: f64,
    inputs: &IdealCoolingInputs<'_>,
    econ: f64,
) -> (f64, f64) {
    let (low, high) = bracket;
    let b0 = low.capacity_w;
    let b1 = high.capacity_w - low.capacity_w;
    let s0 = low.shr * low.capacity_w;
    let s1 = high.shr * high.capacity_w - s0;
    let h_slope = high.blower_fan_w - low.blower_fan_w;
    let startup = inputs.startup_multiplier;
    let (points, count) = bracket_breakpoints(bracket, cap_pre_startup, startup, econ);

    let evaluate = |frac: f64| -> f64 {
        bracket_delivery(
            bracket,
            cap_pre_startup,
            startup,
            econ,
            inputs.oa_fan_power_w,
            frac.clamp(0.0, 1.0),
        )
    };
    let mut best = f64::NEG_INFINITY;
    let mut best_f = 0.0_f64;
    let consider = |frac: f64, best: &mut f64, best_f: &mut f64| {
        let value = evaluate(frac);
        if value > *best + ROOT_TOLERANCE {
            *best = value;
            *best_f = frac;
        }
    };

    for &point in points.iter().take(count) {
        consider(point, &mut best, &mut best_f);
    }
    for pair in points[..count].windows(2) {
        let lo = pair[0];
        let hi = pair[1];
        if hi <= lo {
            continue;
        }
        let mid = 0.5 * (lo + hi);
        let b_mid = b0 + b1 * mid;
        let u_is_b = b_mid <= cap_pre_startup;
        let (u1, u0) = if u_is_b {
            (b1, b0)
        } else {
            (0.0, cap_pre_startup)
        };
        let t1 = startup * u1;
        let t0 = startup * u0;
        let total_mid = startup * (b_mid.min(cap_pre_startup)).max(0.0);
        let free_branch = total_mid <= econ;
        if free_branch || (econ == 0.0 && u_is_b) {
            continue;
        }
        let qa = s1 * t1;
        let qb = s1 * (t0 - econ) + s0 * t1;
        let qc = s0 * (t0 - econ);
        let d2 = qa * b1 - h_slope * b1 * b1;
        let d1 = 2.0 * qa * b0 - 2.0 * h_slope * b1 * b0;
        let d0 = qb * b0 - qc * b1 - h_slope * b0 * b0;
        let (roots, root_count) = quadratic_roots(d2, d1, d0);
        for root in roots[..root_count].iter().copied() {
            if root > lo && root < hi && b0 + b1 * root > 0.0 {
                consider(root, &mut best, &mut best_f);
            }
        }
    }
    if best.is_finite() && best > 0.0 {
        (best, best_f)
    } else {
        (0.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IdealCoolingInputs, IdealCoolingMode, IdealCoolingOutcome, IdealCoolingSolution,
        IdealCoolingStage, delivery_w, solve_ideal_cooling,
    };
    use crate::hvac::speed_control::StartupConfig;

    fn stage(capacity_w: f64, shr: f64, blower_fan_w: f64) -> IdealCoolingStage {
        IdealCoolingStage {
            capacity_w,
            shr,
            blower_fan_w,
        }
    }

    fn solve(
        stages: &[IdealCoolingStage],
        mode: IdealCoolingMode,
        request_w: f64,
        startup_multiplier: f64,
        economizer_credit_w: f64,
        oa_fan_power_w: f64,
        max_capacity_fraction: f64,
    ) -> IdealCoolingOutcome {
        solve_ideal_cooling(&IdealCoolingInputs {
            stages,
            mode,
            request_w,
            startup_multiplier,
            economizer_credit_w,
            oa_fan_power_w,
            max_capacity_fraction,
        })
    }

    fn solution(outcome: IdealCoolingOutcome) -> IdealCoolingSolution {
        outcome
            .solution
            .expect("the solver must select a delivering solution")
    }

    #[test]
    fn zero_fan_shr_only_inversion_solves_exact_total() {
        let stages = [stage(10_000.0, 0.75, 0.0)];
        let outcome = solve(
            &stages,
            IdealCoolingMode::SingleSpeed,
            3_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);
        assert!((selected.net_sensible_w - 3_000.0).abs() < 1e-9);
        assert!(
            (selected.part_load_ratio - 0.4).abs() < 1e-12,
            "T = R / SHR = 4000 W must be 40% of the 10000 W stage, got {}",
            selected.part_load_ratio
        );
    }

    #[test]
    fn nonzero_fan_rated_point_inverts_to_1619_12_w_total() {
        // At 1619.12 W full-on capacity with SHR 0.75 and 214.34 W fan
        // heat, the served-zone net sensible delivery is exactly 1000 W.
        let stages = [stage(1_619.12, 0.75, 214.34)];
        let outcome = solve(
            &stages,
            IdealCoolingMode::SingleSpeed,
            1_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);
        let total = selected.part_load_ratio * 1_619.12;
        assert!(
            (total - 1_619.12).abs() < 1e-6,
            "the inverted total must be 1619.12 W, got {total}"
        );
        assert!((selected.net_sensible_w - 1_000.0).abs() < 1e-9);
    }

    #[test]
    fn post_dse_closure_inverts_the_routed_request() {
        const REQUEST_W: f64 = -4_000.0;
        const DSE: f64 = 0.8;
        let pre_dse_request = -(REQUEST_W / DSE);
        let stages = [stage(10_000.0, 0.75, 150.0)];
        let selected = solution(solve(
            &stages,
            IdealCoolingMode::SingleSpeed,
            pre_dse_request,
            1.0,
            200.0,
            50.0,
            1.0,
        ));
        assert!((selected.net_sensible_w - pre_dse_request).abs() < 1e-9);
        assert!(
            (DSE * selected.net_sensible_w + REQUEST_W).abs() < 1e-9,
            "post-DSE delivery must close on the requested net sensible watts"
        );
    }

    #[test]
    fn rational_shr_discrete_economizer_counterexample_solves_exact_quadratic() {
        // Distinct rational SHRs plus economizer credit make the bracket
        // delivery a quadratic rational function of the stage weight. The
        // rational request 2016.6667 W is the counterexample value the exact
        // quadratic branch must invert without a linear approximation.
        let stages = [stage(2_000.0, 0.75, 100.0), stage(4_000.0, 0.6, 200.0)];
        let request_w = 2_016.666_7;
        let outcome = solve(
            &stages,
            IdealCoolingMode::Discrete,
            request_w,
            1.0,
            300.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);
        assert!(
            (selected.net_sensible_w - request_w).abs() < 1e-5,
            "quadratic branch must deliver {request_w} W, got {}",
            selected.net_sensible_w
        );
        assert!(
            selected.speed_index == 0 && selected.speed_frac > 0.0 && selected.speed_frac < 1.0,
            "the request must land inside the discrete bracket, got index {} frac {}",
            selected.speed_index,
            selected.speed_frac
        );
        let frac = selected.speed_frac;
        let b = 2_000.0 + 2_000.0 * frac;
        let s_ext = 1_500.0 + 900.0 * frac;
        let h = 100.0 + 100.0 * frac;
        let delivered = s_ext / b * (b - 300.0) + 300.0 - h;
        assert!(
            (delivered - request_w).abs() < 1e-5,
            "the analytic rational form must agree at the root, got {delivered}"
        );
    }

    #[test]
    fn capacity_clamp_is_applied_inside_delivery_not_scaled_onto_net_sensible() {
        let stages = [stage(2_000.0, 0.75, 200.0), stage(8_000.0, 0.75, 200.0)];
        let full_on = delivery_w(8_000.0, 0.75, 0.0, 200.0);
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            50_000.0,
            1.0,
            0.0,
            0.0,
            0.25,
        );
        let selected = solution(outcome);
        let capped_full_on = delivery_w(0.25 * 8_000.0, 0.75, 0.0, 200.0);
        assert!((full_on - 5_800.0).abs() < 1e-12);
        assert!((0.25 * full_on - 1_450.0).abs() < 1e-12);
        assert!((capped_full_on - 1_300.0).abs() < 1e-12);
        assert!(
            (selected.net_sensible_w - capped_full_on).abs() < 1e-9,
            "the cap must clip capacity inside D, not multiply net sensible by c: got {}",
            selected.net_sensible_w
        );
        assert!((outcome.max_net_sensible_w - 1_300.0).abs() < 1e-9);
    }

    #[test]
    fn single_speed_and_multi_stage_cap_vs_startup_orderings_differ() {
        let startup = 0.8;
        let cap_fraction = 0.4;
        let single = solve(
            &[stage(4_000.0, 0.75, 0.0)],
            IdealCoolingMode::SingleSpeed,
            50_000.0,
            startup,
            0.0,
            0.0,
            cap_fraction,
        );
        let multi_stages = [stage(4_000.0, 0.75, 0.0), stage(8_000.0, 0.75, 0.0)];
        let multi = solve(
            &multi_stages,
            IdealCoolingMode::VariableSpeed,
            50_000.0,
            startup,
            0.0,
            0.0,
            cap_fraction,
        );
        let discrete = solve(
            &multi_stages,
            IdealCoolingMode::Discrete,
            50_000.0,
            startup,
            0.0,
            0.0,
            cap_fraction,
        );
        // Single-speed caps after startup: T = min(m*C, C*c) = 1600 W.
        // Below-low multi caps before startup: T = m*min(C0, C_top*c) = 2560 W.
        let single_net = solution(single).net_sensible_w;
        let multi_net = solution(multi).net_sensible_w;
        let discrete_net = solution(discrete).net_sensible_w;
        assert!((single_net - 1_200.0).abs() < 1e-9, "got {single_net}");
        assert!((multi_net - 1_920.0).abs() < 1e-9, "got {multi_net}");
        assert!((discrete_net - 1_920.0).abs() < 1e-9, "got {discrete_net}");
    }

    #[test]
    fn startup_preview_copy_matches_single_advance_without_mutating_runtime() {
        let runtime = StartupConfig {
            c_d: 0.25,
            time_since_start_min: 0.0,
            was_on: false,
            reset_count: 0,
        };
        let mut preview = runtime;
        let preview_multiplier = preview.capacity_multiplier(true, 1.0);
        assert_eq!(
            runtime.time_since_start_min, 0.0,
            "copy-based preview must not advance the real startup timer"
        );
        assert_eq!(runtime.reset_count, 0);
        assert!(preview_multiplier < 1.0);

        let mut advanced = runtime;
        let actual_multiplier = advanced.capacity_multiplier(true, 1.0);
        assert_eq!(preview_multiplier, actual_multiplier);
        assert_eq!(advanced.time_since_start_min, preview.time_since_start_min);
        assert_eq!(advanced.reset_count, preview.reset_count);

        let next = advanced.capacity_multiplier(true, 1.0);
        assert!(
            advanced.time_since_start_min > preview.time_since_start_min,
            "a second advance must move the timer past the single-step preview"
        );
        assert!(next >= actual_multiplier);
    }

    #[test]
    fn variable_and_discrete_brackets_cross_the_economizer_branch() {
        let stages = [stage(2_000.0, 0.8, 100.0), stage(8_000.0, 0.8, 400.0)];
        // Free-cooling request below the branch boundary: T = R + H(f) <= e.
        let free = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            3_000.0,
            1.0,
            5_000.0,
            0.0,
            1.0,
        );
        let free_solution = solution(free);
        assert!((free_solution.net_sensible_w - 3_000.0).abs() < 1e-9);
        assert!(
            free_solution.total_before_startup_w <= 5_000.0,
            "free-cooling branch must keep T <= e, got {}",
            free_solution.total_before_startup_w
        );
        // DX request above the branch boundary: T >= e with coil SHR applied.
        let dx = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            5_000.0,
            1.0,
            5_000.0,
            0.0,
            1.0,
        );
        let dx_solution = solution(dx);
        assert!((dx_solution.net_sensible_w - 5_000.0).abs() < 1e-9);
        assert!(dx_solution.total_before_startup_w >= 5_000.0);

        let discrete_free = solution(solve(
            &stages,
            IdealCoolingMode::Discrete,
            3_000.0,
            1.0,
            5_000.0,
            0.0,
            1.0,
        ));
        assert!((discrete_free.net_sensible_w - 3_000.0).abs() < 1e-9);
        assert!(discrete_free.speed_frac > 0.0 && discrete_free.speed_frac < 0.5);
        let discrete_dx = solution(solve(
            &stages,
            IdealCoolingMode::Discrete,
            5_000.0,
            1.0,
            5_000.0,
            0.0,
            1.0,
        ));
        assert!((discrete_dx.net_sensible_w - 5_000.0).abs() < 1e-9);
        assert!(discrete_dx.speed_frac > 0.5);
    }

    #[test]
    fn nonpositive_stage_zero_ladder_still_reaches_a_delivering_higher_stage() {
        let stages = [stage(1_000.0, 0.1, 500.0), stage(4_000.0, 0.8, 600.0)];
        let variable = solution(solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            1_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        ));
        assert!((variable.net_sensible_w - 1_000.0).abs() < 1e-9);
        assert!(
            variable.speed_index == 0 && variable.speed_frac > 0.0,
            "signed endpoints must bracket into the delivering higher stage"
        );
        let discrete = solution(solve(
            &stages,
            IdealCoolingMode::Discrete,
            1_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        ));
        assert!((discrete.net_sensible_w - 1_000.0).abs() < 1e-9);
        assert!(discrete.speed_index == 0 && discrete.speed_frac > 0.0);
    }

    #[test]
    fn zero_corrected_top_stage_does_not_hide_lower_stage_delivery() {
        let stages = [stage(4_000.0, 0.8, 100.0), stage(0.0, 0.6, 0.0)];
        for mode in [IdealCoolingMode::VariableSpeed, IdealCoolingMode::Discrete] {
            let outcome = solve(&stages, mode, 500.0, 1.0, 0.0, 0.0, 1.0);
            let selected = solution(outcome);
            assert!(
                (selected.net_sensible_w - 500.0).abs() < 1e-9,
                "{mode:?}: a zero top-stage curve must not suppress the delivering lower stage"
            );
            assert!(outcome.max_net_sensible_w >= 500.0);
        }
    }

    #[test]
    fn nonpositive_reachable_net_sensible_fails_closed() {
        let cooling_free = [stage(1_000.0, 0.1, 500.0)];
        for mode in [
            IdealCoolingMode::SingleSpeed,
            IdealCoolingMode::VariableSpeed,
            IdealCoolingMode::Discrete,
        ] {
            let outcome = solve(&cooling_free, mode, 1_000.0, 1.0, 0.0, 0.0, 1.0);
            assert!(outcome.solution.is_none(), "{mode:?} must hold off");
            assert_eq!(outcome.max_net_sensible_w, 0.0);
        }
        let nonpositive_ladder = [stage(1_000.0, 0.1, 500.0), stage(2_000.0, 0.1, 900.0)];
        let outcome = solve(
            &nonpositive_ladder,
            IdealCoolingMode::Discrete,
            1_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        assert!(outcome.solution.is_none());
        assert_eq!(outcome.max_net_sensible_w, 0.0);

        let stages = [stage(4_000.0, 0.75, 100.0)];
        for bad_request in [f64::NAN, f64::INFINITY, 0.0, -500.0] {
            let outcome = solve(
                &stages,
                IdealCoolingMode::SingleSpeed,
                bad_request,
                1.0,
                0.0,
                0.0,
                1.0,
            );
            assert!(outcome.solution.is_none());
            assert!(outcome.max_net_sensible_w.is_finite());
        }
    }

    #[test]
    fn single_speed_cycling_solves_across_cap_and_economizer_crossings() {
        let stages = [stage(8_000.0, 0.75, 500.0)];
        let unsaturated = solution(solve(
            &stages,
            IdealCoolingMode::SingleSpeed,
            3_500.0,
            1.0,
            5_000.0,
            0.0,
            0.5,
        ));
        assert!(
            (unsaturated.part_load_ratio - 2.0 / 3.0).abs() < 1e-12,
            "the capped DX piece must solve at p=2/3, got {}",
            unsaturated.part_load_ratio
        );
        assert!((unsaturated.net_sensible_w - 3_500.0).abs() < 1e-9);

        let saturated = solution(solve(
            &stages,
            IdealCoolingMode::SingleSpeed,
            10_000.0,
            1.0,
            5_000.0,
            0.0,
            0.5,
        ));
        assert!(
            (saturated.part_load_ratio - 0.8).abs() < 1e-12,
            "the maximum is at T=E and p=0.8, before free cooling declines, got {}",
            saturated.part_load_ratio
        );
        assert!((saturated.net_sensible_w - 3_600.0).abs() < 1e-9);
    }

    #[test]
    fn discrete_nonmonotonic_economizer_bracket_inverts_and_saturates_at_its_interior_maximum() {
        let stages = [stage(200.0, 0.8, 0.0), stage(800.0, 0.1, 100.0)];
        let expected_frac = (libm::sqrt(14.0) - 3.0) / 9.0;
        let capacity_w = 200.0 + 600.0 * expected_frac;
        let sensible_ext_w = 160.0 - 80.0 * expected_frac;
        let fan_w = 100.0 * expected_frac;
        let expected_max_w = delivery_w(capacity_w, sensible_ext_w / capacity_w, 100.0, fan_w);
        assert!(expected_max_w > 180.0);

        let unsaturated_request_w = expected_max_w - 1.0;
        let unsaturated = solution(solve(
            &stages,
            IdealCoolingMode::Discrete,
            unsaturated_request_w,
            1.0,
            100.0,
            0.0,
            1.0,
        ));
        assert!((unsaturated.net_sensible_w - unsaturated_request_w).abs() < 1e-9);
        assert!(
            unsaturated.speed_frac > 0.0 && unsaturated.speed_frac < expected_frac,
            "the request above both stage endpoints must use the lower physical root, got {}",
            unsaturated.speed_frac
        );

        let saturated_outcome = solve(
            &stages,
            IdealCoolingMode::Discrete,
            10_000.0,
            1.0,
            100.0,
            0.0,
            1.0,
        );
        let saturated = solution(saturated_outcome);
        assert!(
            (saturated.speed_frac - expected_frac).abs() < 1e-12,
            "saturation must use the interior stationary point, got {}",
            saturated.speed_frac
        );
        assert!((saturated.net_sensible_w - expected_max_w).abs() < 1e-9);
        assert!((saturated_outcome.max_net_sensible_w - expected_max_w).abs() < 1e-9);
    }

    #[test]
    fn variable_saturation_stays_on_the_reachable_capped_bracket() {
        let stages = [stage(2_000.0, 1.0, 0.0), stage(8_000.0, 0.5, 1_000.0)];
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            10_000.0,
            1.0,
            0.0,
            0.0,
            0.5,
        );
        let selected = solution(outcome);

        // The 4000 W cap is reached one third of the way through the bracket.
        // Beyond that point total capacity stays fixed while SHR and fan power
        // continue blending, so the cap crossing is the reachable maximum.
        let frac = 1.0 / 3.0;
        let shr = 2.0 / 3.0 + 0.5 / 3.0;
        let fan_w = 1_000.0 / 3.0;
        let expected_net_w = delivery_w(4_000.0, shr, 0.0, fan_w);
        assert!((expected_net_w - 3_000.0).abs() < 1e-9);
        assert!(
            (selected.speed_frac - frac).abs() < 1e-12,
            "saturation must use the cap-crossing bracket weight, got {}",
            selected.speed_frac
        );
        assert!(
            (selected.net_sensible_w - expected_net_w).abs() < 1e-9,
            "saturation must not borrow the low stage's SHR and zero fan at an unreachable 4000 W point: got {} W",
            selected.net_sensible_w
        );
        assert!((outcome.max_net_sensible_w - expected_net_w).abs() < 1e-9);
    }

    #[test]
    fn variable_nonmonotonic_bracket_inverts_below_its_interior_maximum() {
        let stages = [stage(2_000.0, 1.0, 0.0), stage(8_000.0, 0.5, 1_000.0)];
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            3_200.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);

        // N(f) = 2000 + 4000 f - 3000 f^2 has no endpoint bracket for
        // 3200 W, but it crosses that request twice below its 3333 W vertex.
        // The lower-stage root is the physical selection.
        let expected_frac = (10.0 - libm::sqrt(10.0)) / 15.0;
        assert!(
            (selected.speed_frac - expected_frac).abs() < 1e-12,
            "the request must use the lower root rather than saturating at the vertex, got {}",
            selected.speed_frac
        );
        assert!(
            (selected.net_sensible_w - 3_200.0).abs() < 1e-9,
            "an unsaturated request below the interior maximum must close exactly, got {} W",
            selected.net_sensible_w
        );
        assert!((outcome.max_net_sensible_w - 10_000.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn variable_saturation_finds_the_interior_bracket_maximum() {
        let stages = [stage(2_000.0, 1.0, 0.0), stage(8_000.0, 0.5, 1_000.0)];
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            10_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);

        // Without a cap, N(f) = 2000 + 4000 f - 3000 f^2 on this
        // zero-economizer bracket. Its vertex is f = 2/3, between the
        // 2000 W and 3000 W stage endpoints.
        let frac = 2.0 / 3.0;
        let capacity_w = 2_000.0 + 6_000.0 * frac;
        let shr = 1.0 - 0.5 * frac;
        let fan_w = 1_000.0 * frac;
        let expected_net_w = delivery_w(capacity_w, shr, 0.0, fan_w);
        assert!((expected_net_w - 10_000.0 / 3.0).abs() < 1e-9);
        assert!(
            (selected.speed_frac - frac).abs() < 1e-12,
            "saturation must use the interior vertex, got {}",
            selected.speed_frac
        );
        assert!(
            (selected.net_sensible_w - expected_net_w).abs() < 1e-9,
            "saturation must use the bracket's interior maximum, got {} W",
            selected.net_sensible_w
        );
        assert!((outcome.max_net_sensible_w - expected_net_w).abs() < 1e-9);
    }

    #[test]
    fn variable_speed_interior_request_solves_exact_bracket_root_consistent_with_interpolated_capacity()
     {
        let stages = [stage(4_000.0, 0.80, 120.0), stage(8_000.0, 0.65, 300.0)];
        let request_w = 3_990.0;
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            request_w,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);

        // Exact bracket delivery equation:
        // N(f) = (0.80 - 0.15 f) * (4000 + 4000 f) - (120 + 180 f) = 3990
        // 600 f^2 - 2420 f + 910 = 0 -> lowest root in [0, 1].
        let expected_f = (2_420.0 - libm::sqrt(2_420.0 * 2_420.0 - 4.0 * 600.0 * 910.0)) / 1_200.0;
        let expected_total_w = 4_000.0 + 4_000.0 * expected_f;
        let expected_shr = 0.80 - 0.15 * expected_f;
        let expected_latent_w = (1.0 - expected_shr) * expected_total_w;

        let bracket_total_w = (1.0 - selected.speed_frac) * 4_000.0 + selected.speed_frac * 8_000.0;
        let selected_shr = (1.0 - selected.speed_frac) * 0.80 + selected.speed_frac * 0.65;
        let actual_latent_w = (1.0 - selected_shr) * selected.total_before_startup_w;

        assert_eq!(selected.speed_index, 0);
        assert!(
            (selected.speed_frac - expected_f).abs() < 1e-8,
            "variable-speed interior root must solve N(f) = {request_w} with T = b(f): \
             expected f = {expected_f:.9}, got {}",
            selected.speed_frac
        );
        assert!(
            (selected.total_before_startup_w - expected_total_w).abs() < 1e-6,
            "selected total capacity must match b(f): expected {expected_total_w:.6} W, got {:.6} W",
            selected.total_before_startup_w
        );
        assert!(
            (selected.total_before_startup_w - bracket_total_w).abs() < 1e-6,
            "total capacity {:.6} W must equal interpolated bracket capacity b(f) = {bracket_total_w:.6} W",
            selected.total_before_startup_w
        );
        assert!(
            (actual_latent_w - expected_latent_w).abs() < 1e-6,
            "latent capacity must match the exact operating point: expected {expected_latent_w:.6} W, got {actual_latent_w:.6} W"
        );
        assert!((selected.net_sensible_w - request_w).abs() < 1e-6);
    }

    #[test]
    fn variable_speed_non_monotonic_bracket_selects_lowest_exact_root_over_endpoint_interpolation()
    {
        let stages = [stage(2_000.0, 1.0, 0.0), stage(8_000.0, 0.5, 1_000.0)];
        let request_w = 3_000.0;
        let outcome = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            request_w,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let selected = solution(outcome);

        // N(f) = 2000 + 4000 f - 3000 f^2 hits 3000 W at both f = 1/3 and f = 1.
        // The exact bracket solver must select the lowest-stage root f = 1/3
        // (total 4000 W) rather than jumping to the high endpoint f = 1 (8000 W).
        let expected_f = 1.0 / 3.0;
        let expected_total_w = 4_000.0;
        assert_eq!(selected.speed_index, 0);
        assert!(
            (selected.speed_frac - expected_f).abs() < 1e-9,
            "non-monotonic bracket must select lowest root f = {expected_f:.9}, got {}",
            selected.speed_frac
        );
        assert!(
            (selected.total_before_startup_w - expected_total_w).abs() < 1e-6,
            "total capacity at f = 1/3 must be {expected_total_w:.1} W, got {:.6} W",
            selected.total_before_startup_w
        );
        assert!((selected.net_sensible_w - request_w).abs() < 1e-6);

        // Above the interior peak (10000/3 W at f = 2/3), saturation must cap at
        // the bracket peak (total = 6000 W, net = 3333.333 W) rather than a free-total value.
        let saturated = solve(
            &stages,
            IdealCoolingMode::VariableSpeed,
            4_000.0,
            1.0,
            0.0,
            0.0,
            1.0,
        );
        let sat_solution = solution(saturated);
        let peak_f = 2.0 / 3.0;
        let peak_total_w = 6_000.0;
        let peak_net_w = 10_000.0 / 3.0;
        assert_eq!(sat_solution.speed_index, 0);
        assert!((sat_solution.speed_frac - peak_f).abs() < 1e-9);
        assert!((sat_solution.total_before_startup_w - peak_total_w).abs() < 1e-6);
        assert!((sat_solution.net_sensible_w - peak_net_w).abs() < 1e-6);
        assert!((saturated.max_net_sensible_w - peak_net_w).abs() < 1e-6);
    }

    #[test]
    fn multi_stage_saturation_matches_independent_ceiling_across_caps_and_economizer_branches() {
        fn net_delivery(total_w: f64, shr: f64, econ_w: f64, fan_w: f64) -> f64 {
            let total_w = total_w.max(0.0);
            let econ_w = econ_w.max(0.0);
            shr.clamp(0.0, 1.0) * (total_w - econ_w).max(0.0) + total_w.min(econ_w) - fan_w
        }

        let ladders = [
            [stage(2_000.0, 1.0, 0.0), stage(8_000.0, 0.5, 1_000.0)],
            [stage(200.0, 0.8, 0.0), stage(800.0, 0.1, 100.0)],
        ];
        let startup = 0.65;
        let oa_fan_w = 20.0;
        for stages in ladders {
            for mode in [IdealCoolingMode::VariableSpeed, IdealCoolingMode::Discrete] {
                for cap_fraction in [0.25, 0.55, 1.0] {
                    for econ_w in [0.0, 100.0, 500.0] {
                        let cap_w = stages
                            .iter()
                            .map(|stage| stage.capacity_w)
                            .fold(0.0_f64, f64::max)
                            * cap_fraction;
                        let outcome = solve(
                            &stages,
                            mode,
                            1_000_000.0,
                            startup,
                            econ_w,
                            oa_fan_w,
                            cap_fraction,
                        );
                        let selected = solution(outcome);

                        let (actual_total_w, actual_shr, actual_econ_w, actual_fan_w) =
                            if selected.part_load_ratio < 1.0 {
                                let p = selected.part_load_ratio;
                                (
                                    startup * selected.total_before_startup_w,
                                    stages[0].shr,
                                    econ_w * p,
                                    (stages[0].blower_fan_w + oa_fan_w) * p,
                                )
                            } else {
                                let low = stages[selected.speed_index];
                                let high = stages[(selected.speed_index + 1).min(stages.len() - 1)];
                                let f = selected.speed_frac;
                                let capacity_w = (1.0 - f) * low.capacity_w + f * high.capacity_w;
                                let shr = match mode {
                                    IdealCoolingMode::VariableSpeed => {
                                        (1.0 - f) * low.shr + f * high.shr
                                    }
                                    IdealCoolingMode::Discrete => {
                                        ((1.0 - f) * low.shr * low.capacity_w
                                            + f * high.shr * high.capacity_w)
                                            / capacity_w
                                    }
                                    IdealCoolingMode::SingleSpeed => unreachable!(),
                                };
                                (
                                    startup * selected.total_before_startup_w,
                                    shr,
                                    econ_w,
                                    selected.blower_full_on_w + oa_fan_w,
                                )
                            };
                        let reconstructed_w =
                            net_delivery(actual_total_w, actual_shr, actual_econ_w, actual_fan_w);
                        assert!(
                            (reconstructed_w - selected.net_sensible_w).abs() < 1e-8,
                            "{mode:?} cap={cap_fraction} econ={econ_w}: selected operating point \
                             reconstructs {reconstructed_w} W, solver reports {} W",
                            selected.net_sensible_w
                        );

                        let mut dense_max_w = f64::NEG_INFINITY;
                        for i in 0..=4_000 {
                            let p = i as f64 / 4_000.0;
                            let total_w = startup * (stages[0].capacity_w * p).min(cap_w);
                            dense_max_w = dense_max_w.max(net_delivery(
                                total_w,
                                stages[0].shr,
                                econ_w * p,
                                (stages[0].blower_fan_w + oa_fan_w) * p,
                            ));
                            let low = stages[0];
                            let high = stages[1];
                            let capacity_w = (1.0 - p) * low.capacity_w + p * high.capacity_w;
                            let shr = match mode {
                                IdealCoolingMode::VariableSpeed => {
                                    (1.0 - p) * low.shr + p * high.shr
                                }
                                IdealCoolingMode::Discrete => {
                                    ((1.0 - p) * low.shr * low.capacity_w
                                        + p * high.shr * high.capacity_w)
                                        / capacity_w
                                }
                                IdealCoolingMode::SingleSpeed => unreachable!(),
                            };
                            let total_w = startup * capacity_w.min(cap_w);
                            let fan_w =
                                (1.0 - p) * low.blower_fan_w + p * high.blower_fan_w + oa_fan_w;
                            dense_max_w =
                                dense_max_w.max(net_delivery(total_w, shr, econ_w, fan_w));
                        }
                        assert!(
                            (selected.net_sensible_w - dense_max_w).abs() < 0.02,
                            "{mode:?} cap={cap_fraction} econ={econ_w}: saturation must match \
                             the independent delivery ceiling {dense_max_w} W, got {} W",
                            selected.net_sensible_w
                        );
                        assert!(
                            (outcome.max_net_sensible_w - selected.net_sensible_w).abs() < 1e-9
                        );
                    }
                }
            }
        }
    }
}
