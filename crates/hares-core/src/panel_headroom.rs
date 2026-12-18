//! Instantaneous electrical-panel headroom from the live service, the raw
//! utility voltage and the retained aggregate solved nets.
//!
//! Both observation channels read this one pure calculation, so the telemetry
//! snapshot and the live zero-allocation executor agree bitwise.

use hares_types::ElectricalService;

/// The instantaneous headroom below a declared panel's capacity for the
/// current aggregate active and reactive power.
///
/// `panel_headroom_w` is the further active import the panel can carry at the
/// current reactive power before the apparent-power circle is reached;
/// `panel_headroom_va` is the apparent-power margin below the breaker rating.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PanelHeadroom {
    /// Unity-power-factor active import headroom (W).
    pub(crate) headroom_w: f64,
    /// Apparent-power headroom (VA).
    pub(crate) headroom_va: f64,
}

impl PanelHeadroom {
    /// Both unscorable channels report `NaN` at every pre-step, unrated or
    /// non-finite input.
    const NAN: Self = Self {
        headroom_w: f64::NAN,
        headroom_va: f64::NAN,
    };

    /// A utility outage reports an exactly zeroed pair of margins.
    const OUTAGE: Self = Self {
        headroom_w: 0.0,
        headroom_va: 0.0,
    };
}

/// Computes the instantaneous panel headroom for `service` at the raw utility
/// voltage `voltage_pu` and the retained aggregate solved nets `(p, q)`.
///
/// The guard order is part of the contract:
/// 1. Before the first completed step, without a declared main breaker, or on
///    any non-finite or negative voltage input, both channels are `NaN`.
/// 2. A raw utility outage (`voltage_pu == 0.0`, including `-0.0`) is
///    `(0.0, 0.0)`, matching `GridState::grid_outage()`, whether the bus is
///    dead or held by an island source.
/// 3. Otherwise the capacity is `main_breaker_a * power_voltage_factor_v() *
///    voltage_pu`, `headroom_va = capacity - libm::hypot(p, q)`, and
///    `headroom_w` is the factored-radicand active margin at fixed reactive
///    power (`NaN` once `|Q|` exceeds the capacity).
pub(crate) fn panel_headroom(
    service: ElectricalService,
    initialized: bool,
    voltage_pu: f64,
    active_power_w: f64,
    reactive_power_var: f64,
) -> PanelHeadroom {
    if !initialized || !active_power_w.is_finite() || !reactive_power_var.is_finite() {
        return PanelHeadroom::NAN;
    }
    let Some(capacity_va) = service.nominal_capacity_va(voltage_pu) else {
        return PanelHeadroom::NAN;
    };
    if voltage_pu == 0.0 {
        return PanelHeadroom::OUTAGE;
    }
    let headroom_va = capacity_va - libm::hypot(active_power_w, reactive_power_var);
    let q_abs = reactive_power_var.abs();
    let headroom_w = if q_abs > capacity_va {
        f64::NAN
    } else {
        // Factored radicand: exact zero at |Q| == capacity and no squaring
        // overflow or cancellation near the circle boundary.
        ((capacity_va - q_abs) * (capacity_va + q_abs)).sqrt() - active_power_w
    };
    PanelHeadroom {
        headroom_w,
        headroom_va,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::{BusbarRule, ElectricalService, ElectricalStandard, ServicePhase};

    fn split_phase(main_breaker_a: Option<u32>) -> ElectricalService {
        ElectricalService {
            main_breaker_a,
            ..ElectricalService::north_america_split_phase()
        }
    }

    fn headroom(service: ElectricalService, p: f64, q: f64) -> PanelHeadroom {
        panel_headroom(service, true, 1.0, p, q)
    }

    #[test]
    fn split_phase_active_and_reactive_margins_match_the_analytical_values() {
        let service = split_phase(Some(100));
        // 100 A * 240 V = 24 000 VA.
        let import = headroom(service, 10_000.0, 0.0);
        assert_eq!(import.headroom_w, 14_000.0);
        assert_eq!(import.headroom_va, 14_000.0);

        let pv_export = headroom(service, -4_000.0, 0.0);
        assert_eq!(pv_export.headroom_w, 28_000.0);
        assert_eq!(pv_export.headroom_va, 20_000.0);

        let export_overload = headroom(service, -30_000.0, 0.0);
        assert_eq!(export_overload.headroom_w, 54_000.0);
        assert_eq!(export_overload.headroom_va, -6_000.0);

        let reactive_overload = headroom(service, 0.0, 30_000.0);
        assert!(reactive_overload.headroom_w.is_nan());
        assert!(reactive_overload.headroom_va < 0.0);
        assert_eq!(reactive_overload.headroom_va, -6_000.0);
    }

    #[test]
    fn mixed_active_and_reactive_interior_circle_margins_match_exact_geometry() {
        // 100 A * 240 V = 24 000 VA = 5 * 4 800 VA.
        // At P = 10 800 W (= 3 * 3 600) and |Q| = 14 400 var (= 4 * 3 600 = 3 * 4 800):
        // - apparent power |S| = 5 * 3 600 = 18 000 VA, so headroom_va = 6 000 VA;
        // - circle active intercept sqrt(S_cap^2 - Q^2) = 4 * 4 800 = 19 200 W,
        //   so headroom_w = 19 200 - 10 800 = 8 400 W.
        let service = split_phase(Some(100));
        for q in [14_400.0, -14_400.0] {
            let margin = headroom(service, 10_800.0, q);
            assert_eq!(margin.headroom_w, 8_400.0);
            assert_eq!(margin.headroom_va, 6_000.0);
        }
    }

    #[test]
    fn exact_capacity_reactive_boundary_is_the_negative_active_power() {
        let service = split_phase(Some(100));
        for q in [24_000.0, -24_000.0] {
            let margin = headroom(service, 5_000.0, q);
            assert_eq!(
                margin.headroom_w, -5_000.0,
                "exact |Q| == capacity keeps zero radicand, never NaN"
            );
            assert!(
                margin.headroom_va.is_finite() && margin.headroom_va < 0.0,
                "at exact |Q| == capacity the apparent margin is finite negative"
            );
            assert_eq!(
                margin.headroom_va,
                24_000.0 - libm::hypot(5_000.0, q),
                "the apparent margin is capacity minus hypot(P, Q)"
            );
        }
    }

    #[test]
    fn voltage_sag_scales_the_capacity_referenced_to_full_breaker_rating() {
        let service = split_phase(Some(200));
        let sag = panel_headroom(service, true, 0.9, 10_000.0, 0.0);
        // 200 A * 240 V * 0.9 = 43 200 VA.
        assert_eq!(sag.headroom_w, 33_200.0);
        assert_eq!(sag.headroom_va, 33_200.0);
    }

    #[test]
    fn every_service_topology_uses_its_own_power_voltage_factor() {
        let single_120 = ElectricalService {
            phase: ServicePhase::SinglePhase,
            line_to_neutral_v: 120.0,
            line_to_line_v: None,
            standard: ElectricalStandard::Nec,
            busbar_rule: BusbarRule::ServiceRated,
            main_breaker_a: Some(100),
            busbar_rating_a: None,
        };
        let single_230 = ElectricalService {
            main_breaker_a: Some(63),
            ..ElectricalService::iec_single_phase_230v()
        };
        let wye_400 = ElectricalService {
            main_breaker_a: Some(100),
            ..ElectricalService::iec_three_phase_400v()
        };
        for (service, expected_capacity) in [
            (single_120, 12_000.0),
            (single_230, 63.0 * 230.0),
            (wye_400, 100.0 * 3.0_f64.sqrt() * 400.0),
        ] {
            let margin = headroom(service, 1_000.0, 0.0);
            assert_eq!(margin.headroom_va, expected_capacity - 1_000.0);
            assert_eq!(margin.headroom_w, expected_capacity - 1_000.0);
        }
    }

    #[test]
    fn raw_utility_outage_is_zero_for_dead_bus_and_islanded_grid() {
        let service = split_phase(Some(100));
        for voltage_pu in [0.0, -0.0] {
            let margin = panel_headroom(service, true, voltage_pu, 10_000.0, 3_000.0);
            assert_eq!(margin.headroom_w.to_bits(), 0.0_f64.to_bits());
            assert_eq!(margin.headroom_va.to_bits(), 0.0_f64.to_bits());
        }
    }

    #[test]
    fn unrated_pre_step_and_non_finite_inputs_report_nan_pairs() {
        let rated = split_phase(Some(100));
        let unrated = split_phase(None);
        assert!(headroom(unrated, 1_000.0, 0.0).headroom_w.is_nan());
        assert!(headroom(unrated, 1_000.0, 0.0).headroom_va.is_nan());

        let unrated_outage = panel_headroom(unrated, true, 0.0, 0.0, 0.0);
        assert!(unrated_outage.headroom_w.is_nan());
        assert!(unrated_outage.headroom_va.is_nan());

        let pre_step = panel_headroom(rated, false, 1.0, 1_000.0, 0.0);
        assert!(pre_step.headroom_w.is_nan());
        assert!(pre_step.headroom_va.is_nan());

        for (voltage_pu, p, q) in [
            (f64::NAN, 1_000.0, 0.0),
            (f64::INFINITY, 1_000.0, 0.0),
            (-0.1, 1_000.0, 0.0),
            (1.0, f64::NAN, 0.0),
            (1.0, f64::INFINITY, 0.0),
            (1.0, 1_000.0, f64::NAN),
            (1.0, 1_000.0, f64::NEG_INFINITY),
        ] {
            let margin = panel_headroom(rated, true, voltage_pu, p, q);
            assert!(
                margin.headroom_w.is_nan() && margin.headroom_va.is_nan(),
                "({voltage_pu}, {p}, {q}) must report a NaN pair"
            );
        }
    }

    #[test]
    fn live_breaker_upgrade_adds_capacity_to_both_margins_at_fixed_q_zero() {
        let before = headroom(split_phase(Some(100)), 10_000.0, 0.0);
        let after = headroom(split_phase(Some(200)), 10_000.0, 0.0);
        assert_eq!(after.headroom_w - before.headroom_w, 24_000.0);
        assert_eq!(after.headroom_va - before.headroom_va, 24_000.0);
    }
}
