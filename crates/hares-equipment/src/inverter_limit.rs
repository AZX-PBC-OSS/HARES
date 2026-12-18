//! Shared smart-inverter apparent-power limiting: the VA circle every DER
//! inverter enforces, and the active-power ceiling a dispatch path applies
//! before it commits energy.
//!
//! The functions are allocation-free and sign-agnostic: active power is
//! IEEE injection-positive (positive exports, negative charges) and reactive
//! power follows the HARES bus convention (positive absorbs, negative
//! supplies), and both limits are symmetric in each sign.
//!
//! The circle is continuous: a request inside `P^2 + Q^2 <= S^2` passes
//! through bitwise, and an overloaded request is limited by the inverter's
//! priority alone. There is no minimum power factor here: a Var-priority
//! inverter may deliver `PF = 0.414` at `P = 0.20`, `Q = 0.44` of its rating
//! (IEEE 1547-2018 Table 7's Var-priority example), which a minimum-power-
//! factor clamp would have cut away.

use hares_types::InverterPriority;

/// Enforces `P^2 + Q^2 <= S^2` on one power request, under the inverter's
/// priority, and returns the delivered `(active_w, reactive_var)`.
///
/// A request inside the circle is returned unchanged and bitwise, so the
/// unconstrained path is never perturbed. Beyond it:
///
/// - [`InverterPriority::Watt`] holds active power and clips reactive power
///   to the headroom the delivered `P` leaves.
/// - [`InverterPriority::Var`] holds reactive power and clips active power
///   to the headroom the delivered `Q` leaves.
/// - [`InverterPriority::Cpf`] scales both by `S / |S_requested|`, preserving
///   the constant power factor.
///
/// `s_rated_va` must be positive and finite, and the request finite; the
/// caller validates the inverter rating once at construction.
#[must_use]
pub fn enforce_apparent_power_circle(
    p_w: f64,
    q_var: f64,
    s_rated_va: f64,
    priority: InverterPriority,
) -> (f64, f64) {
    debug_assert!(
        s_rated_va.is_finite() && s_rated_va > 0.0,
        "the inverter's apparent-power rating is positive and finite"
    );
    debug_assert!(
        p_w.is_finite() && q_var.is_finite(),
        "the request is finite"
    );
    let requested_va_sq = p_w * p_w + q_var * q_var;
    let rated_va_sq = s_rated_va * s_rated_va;
    if requested_va_sq <= rated_va_sq {
        return (p_w, q_var);
    }
    match priority {
        InverterPriority::Watt => {
            let p_out = clamp_magnitude(p_w, s_rated_va);
            let q_max = (rated_va_sq - p_out * p_out).max(0.0).sqrt();
            (p_out, q_var.clamp(-q_max, q_max))
        }
        InverterPriority::Var => {
            let q_out = clamp_magnitude(q_var, s_rated_va);
            let p_max = (rated_va_sq - q_out * q_out).max(0.0).sqrt();
            (clamp_magnitude(p_w, p_max), q_out)
        }
        InverterPriority::Cpf => {
            let scale = s_rated_va / requested_va_sq.sqrt();
            (p_w * scale, q_var * scale)
        }
    }
}

/// The largest active power the inverter may commit this step while keeping
/// the requested reactive power inside the VA circle, in W, under the
/// inverter's priority.
///
/// A dispatch path applies this before it commits energy, so a
/// reactive-priority inverter curtails its active power in the same step it
/// delivers the vars instead of committing energy the circle then revokes.
/// Under `Watt` and `Var`, the result commutes with
/// [`enforce_apparent_power_circle`]: limiting the delivered power by this
/// ceiling leaves the active power unchanged and only re-derives the reactive
/// headroom. Under `Cpf`, this is the active component of the pair scale; the
/// caller must take both delivered components from the circle rather than
/// re-deriving reactive power from this ceiling and scaling the pair twice.
#[must_use]
pub fn pre_commit_active_ceiling_w(
    p_w: f64,
    q_var: f64,
    s_rated_va: f64,
    priority: InverterPriority,
) -> f64 {
    debug_assert!(
        s_rated_va.is_finite() && s_rated_va > 0.0,
        "the inverter's apparent-power rating is positive and finite"
    );
    debug_assert!(
        p_w.is_finite() && q_var.is_finite(),
        "the request is finite"
    );
    let requested_va_sq = p_w * p_w + q_var * q_var;
    let rated_va_sq = s_rated_va * s_rated_va;
    if requested_va_sq <= rated_va_sq {
        return p_w;
    }
    match priority {
        InverterPriority::Watt => clamp_magnitude(p_w, s_rated_va),
        InverterPriority::Var => {
            let q_out = clamp_magnitude(q_var, s_rated_va);
            let p_max = (rated_va_sq - q_out * q_out).max(0.0).sqrt();
            clamp_magnitude(p_w, p_max)
        }
        InverterPriority::Cpf => {
            // The active component of the same pair scale the circle's Cpf
            // arm applies. The caller takes the reactive component from the
            // circle too, rather than applying that scale a second time.
            let scale = s_rated_va / requested_va_sq.sqrt();
            p_w * scale
        }
    }
}

/// The remaining reactive-power magnitude headroom on the VA circle once
/// delivered active power `active_power_w` is known, in var:
/// `sqrt(max(0, S^2 - P^2))`.
///
/// Used after an energy commit to clamp delivered reactive power without
/// curtailing active power a second time. `s_rated_va` must be finite and
/// non-negative, and `active_power_w` must be finite.
#[must_use]
pub fn reactive_headroom_var(s_rated_va: f64, active_power_w: f64) -> f64 {
    debug_assert!(
        s_rated_va.is_finite() && s_rated_va >= 0.0,
        "the inverter's apparent-power rating is non-negative and finite"
    );
    debug_assert!(active_power_w.is_finite(), "active power is finite");
    let p2 = active_power_w * active_power_w;
    (s_rated_va * s_rated_va - p2).max(0.0).sqrt()
}

/// Clamps a signed power to `[-limit, limit]` without touching a value
/// already inside it.
fn clamp_magnitude(value: f64, limit: f64) -> f64 {
    if value > limit {
        limit
    } else if value < -limit {
        -limit
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S_VA: f64 = 10_000.0;
    const PRIORITIES: [InverterPriority; 3] = [
        InverterPriority::Watt,
        InverterPriority::Var,
        InverterPriority::Cpf,
    ];

    /// A request inside the circle is delivered bitwise under every
    /// priority, including IEEE 1547-2018 Table 7's Var-priority example
    /// (`P = 0.20`, `Q = 0.44` of the rating, a power factor of 0.414) that
    /// the legacy 0.8 minimum-power-factor clamp used to cut away.
    #[test]
    fn a_request_inside_the_circle_passes_through_bitwise() {
        let p_w = 0.20 * S_VA;
        let q_var = -0.44 * S_VA;
        let power_factor = p_w / (p_w * p_w + q_var * q_var).sqrt();
        assert!(
            (power_factor - 0.414).abs() < 5e-4,
            "the witness is IEEE Table 7's 0.414 example, got {power_factor}"
        );
        for priority in PRIORITIES {
            assert_eq!(
                enforce_apparent_power_circle(p_w, q_var, S_VA, priority),
                (p_w, q_var),
                "{priority:?} leaves an inside-the-circle request alone"
            );
            assert_eq!(pre_commit_active_ceiling_w(p_w, q_var, S_VA, priority), p_w);
        }
        // The boundary itself is inside: `P^2 + Q^2 == S^2` is delivered.
        assert_eq!(
            enforce_apparent_power_circle(0.0, S_VA, S_VA, InverterPriority::Watt),
            (0.0, S_VA)
        );
        assert_eq!(
            enforce_apparent_power_circle(S_VA, 0.0, S_VA, InverterPriority::Var),
            (S_VA, 0.0)
        );
    }

    /// Watt priority holds active power and clips reactive power to the
    /// remaining headroom, in both directions of charge.
    #[test]
    fn watt_priority_holds_active_power_and_clips_reactive_power() {
        let (p_out, q_out) =
            enforce_apparent_power_circle(0.9 * S_VA, 0.9 * S_VA, S_VA, InverterPriority::Watt);
        assert_eq!(p_out, 0.9 * S_VA);
        let expected_q = (S_VA * S_VA - p_out * p_out).sqrt();
        assert!((q_out - expected_q).abs() < 1e-9);
        assert!((p_out * p_out + q_out * q_out - S_VA * S_VA).abs() < 1e-6);

        // A charging request (negative active power) limits symmetrically.
        let (p_out, q_out) =
            enforce_apparent_power_circle(-0.9 * S_VA, -0.9 * S_VA, S_VA, InverterPriority::Watt);
        assert_eq!(p_out, -0.9 * S_VA);
        assert!((q_out + expected_q).abs() < 1e-9);
    }

    /// Var priority holds reactive power and clips active power, which is
    /// what frees active headroom for a Var-priority storage inverter to
    /// recover into its pack.
    #[test]
    fn var_priority_holds_reactive_power_and_clips_active_power() {
        let (p_out, q_out) =
            enforce_apparent_power_circle(0.9 * S_VA, 0.9 * S_VA, S_VA, InverterPriority::Var);
        assert_eq!(q_out, 0.9 * S_VA);
        let expected_p = (S_VA * S_VA - q_out * q_out).sqrt();
        assert!((p_out - expected_p).abs() < 1e-9);
        // The pre-commit ceiling is the same active power, so the dispatch
        // path can commit it before the circle reruns.
        assert_eq!(
            pre_commit_active_ceiling_w(0.9 * S_VA, 0.9 * S_VA, S_VA, InverterPriority::Var),
            p_out
        );

        // A charging request keeps its sign.
        let (p_out, q_out) =
            enforce_apparent_power_circle(-0.9 * S_VA, 0.9 * S_VA, S_VA, InverterPriority::Var);
        assert_eq!(q_out, 0.9 * S_VA);
        assert!((p_out + expected_p).abs() < 1e-9);

        // A reactive request beyond the whole rating collapses active power
        // to zero and clips the vars to the rating.
        let (p_out, q_out) =
            enforce_apparent_power_circle(1_000.0, 3.0 * S_VA, S_VA, InverterPriority::Var);
        assert_eq!(p_out, 0.0);
        assert_eq!(q_out, S_VA);
    }

    /// Cpf priority scales both components to the rating, preserving the
    /// power factor the request asked for.
    #[test]
    fn cpf_priority_preserves_the_power_factor() {
        let (p_w, q_var) = (S_VA, S_VA);
        let (p_out, q_out) = enforce_apparent_power_circle(p_w, q_var, S_VA, InverterPriority::Cpf);
        let requested_pf = p_w / (p_w * p_w + q_var * q_var).sqrt();
        let delivered_pf = p_out / (p_out * p_out + q_out * q_out).sqrt();
        assert!((requested_pf - delivered_pf).abs() < 1e-12);
        assert!((p_out * p_out + q_out * q_out - S_VA * S_VA).abs() < 1e-6);
        assert!(p_out < p_w && q_out < q_var);
        assert_eq!(
            pre_commit_active_ceiling_w(p_w, q_var, S_VA, InverterPriority::Cpf),
            p_out
        );
    }

    /// The pre-commit ceiling is exactly the active power the post-commit
    /// circle delivers for the same request, so a dispatch path can commit
    /// energy at the ceiling and publish the circle's reactive component
    /// without curtailing active power twice. Under Watt and Var the ceiling
    /// also commutes with the circle on its own, because those priorities
    /// hold one component and clip the other.
    #[test]
    fn the_pre_commit_ceiling_is_the_active_power_the_circle_delivers() {
        let requests = [
            (0.9 * S_VA, 0.9 * S_VA),
            (-0.9 * S_VA, 0.3 * S_VA),
            (2.0 * S_VA, 0.0),
            (0.0, -2.0 * S_VA),
            (0.5 * S_VA, 0.5 * S_VA),
            (0.0, 0.0),
        ];
        for priority in PRIORITIES {
            for (p_w, q_var) in requests {
                let ceiling = pre_commit_active_ceiling_w(p_w, q_var, S_VA, priority);
                let (p_out, q_out) = enforce_apparent_power_circle(p_w, q_var, S_VA, priority);
                assert_eq!(
                    ceiling, p_out,
                    "{priority:?}: the ceiling is the circle's active power"
                );
                if priority != InverterPriority::Cpf {
                    let (again, _) = enforce_apparent_power_circle(ceiling, q_var, S_VA, priority);
                    assert_eq!(
                        again, p_out,
                        "{priority:?}: committing at the ceiling and rerunning the \
                         circle must not curtail active power twice"
                    );
                }
                assert!(
                    p_out * p_out + q_out * q_out <= S_VA * S_VA + 1e-6,
                    "{priority:?}: {p_out} W and {q_out} var inside the circle"
                );
            }
        }
    }

    /// A Var-priority inverter curtails its active power by the reactive
    /// headroom it needs, which is the saving the pre-commit ceiling exists
    /// to bank before the energy commit.
    #[test]
    fn the_var_priority_ceiling_frees_active_power_for_the_requested_vars() {
        let q_var = 0.44 * S_VA;
        let var_ceiling = pre_commit_active_ceiling_w(S_VA, q_var, S_VA, InverterPriority::Var);
        let expected = (S_VA * S_VA - q_var * q_var).sqrt();
        assert!((var_ceiling - expected).abs() < 1e-9);
        assert!(
            var_ceiling < S_VA,
            "a Var-priority request inside the circle curtailed nothing"
        );
        // Watt priority keeps the full active power and takes the vars out
        // of the headroom the full export leaves.
        assert_eq!(
            pre_commit_active_ceiling_w(S_VA, q_var, S_VA, InverterPriority::Watt),
            S_VA
        );
    }

    #[test]
    fn reactive_headroom_var_matches_va_circle_and_clamps_overload_to_zero() {
        assert_eq!(reactive_headroom_var(S_VA, 0.0), S_VA);
        assert_eq!(reactive_headroom_var(S_VA, S_VA), 0.0);
        assert_eq!(reactive_headroom_var(S_VA, -S_VA), 0.0);
        assert_eq!(reactive_headroom_var(S_VA, 1.2 * S_VA), 0.0);
        assert_eq!(reactive_headroom_var(0.0, 0.0), 0.0);
        let q_max = reactive_headroom_var(S_VA, 0.6 * S_VA);
        assert!((q_max - 0.8 * S_VA).abs() < 1e-9, "got {q_max}");
        assert_eq!(reactive_headroom_var(S_VA, -0.6 * S_VA), q_max);
    }
}
