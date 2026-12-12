//! The DC-coupled hybrid battery's shared-inverter DC-bus ladder.
//!
//! A hybrid battery owns one AC inverter shared by the DC PV array and the
//! pack. Each step resolves the DC harvest, the local AC load and the
//! BMS/external intent into a single-commit plan: PV first serves the load,
//! then charges the pack through the DC/DC converter, then the pack serves any
//! residual load and finally the surplus exports. Grid charging follows the
//! net one-way rule: when rectification is needed, every PV DC watt is routed
//! to the pack and the grid serves the load, so the inverter never inverts and
//! rectifies at the same time.
//!
//! The module is deliberately pure: [`plan_step`] turns its inputs into a
//! [`HybridPlan`] with no state and no side effects, so the ladder's
//! conservation identities can be asserted directly. The battery commits the
//! plan's net cell power once and publishes it.

/// The hybrid battery's resolved conversion efficiencies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HybridEfficiencies {
    /// PV DC -> shared AC bus inversion (`eta_i`).
    pub inverter: f64,
    /// PV DC -> battery cell DC/DC (`eta_dc`).
    pub dc_dc: f64,
    /// AC bus -> battery cell, the complete charger path (`eta_c`).
    pub charge: f64,
    /// Battery cell -> AC bus, the complete discharge path (`eta_d`).
    pub discharge: f64,
}

/// The pack's acceptance this step, in cell DC W. Both bounds already carry
/// the temperature derate, the charging-curve LUT and the SOC ceiling, so the
/// planner allocates within them and the commit accepts the plan exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PackCapability {
    /// Maximum cell DC the pack accepts this step (>= 0).
    pub max_charge_w: f64,
    /// Maximum cell DC the pack delivers this step (>= 0).
    pub max_discharge_w: f64,
}

/// The battery's resolved intent for the step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BatteryIntent {
    /// Charge the pack toward `cell_w` (>= 0). `allow_grid` permits AC
    /// rectification when PV cannot cover the request; a solar-only or
    /// islanded step passes `false`.
    Charge { cell_w: f64, allow_grid: bool },
    /// Discharge the pack toward `cell_w` (>= 0).
    Discharge { cell_w: f64 },
    /// Balance the local load: absorb the PV surplus, discharge the residual.
    SelfConsumption,
}

/// The site, DER and operator allowances the ladder allocates within, all W.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HybridAllowances {
    /// Site export budget available to the PV leg.
    pub pv_export_w: f64,
    /// Site export budget available to the battery leg.
    pub battery_export_w: f64,
    /// Operator active-power ceiling (`ControlSignal::PowerLimit`) on the
    /// shared inverter AC terminals; `+inf` when no external limit is set.
    pub operator_power_limit_w: f64,
    /// Whether the grid export rule permits battery export.
    pub battery_export_allowed: bool,
    /// Whether the grid can accept export this step (no outage).
    pub grid_export_allowed: bool,
    /// Whether utility grid charging is permitted this step (no outage).
    /// On-site AC surplus remains available when this is false.
    pub grid_charge_allowed: bool,
    /// Maximum utility AC import while charging. On-site AC surplus is separate.
    pub grid_charge_ac_w: f64,
}

/// One step's resolved hybrid plan, every flow in W.
///
/// DC flows are on the PV/battery DC bus before their conversion efficiency;
/// `p_inv_ac_w` is the net AC power at the shared inverter terminals
/// (positive = absorbing from the AC bus) and `cell_net_w` the net cell DC
/// power (positive = charging).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct HybridPlan {
    /// The available DC harvest this step.
    pub h_dc_w: f64,
    pub pv_to_load_dc_w: f64,
    pub pv_to_pack_dc_w: f64,
    pub pv_export_dc_w: f64,
    pub inverter_clip_dc_w: f64,
    /// The DC above the shared inverter's AC ceiling that the pack recovered
    /// instead of clipping.
    pub clipping_recovery_dc_w: f64,
    /// Harvest curtailed by the operator's `PowerLimit` below the shared
    /// inverter's hardware ceiling.
    pub operator_curtail_dc_w: f64,
    pub site_curtail_dc_w: f64,
    pub der_curtail_dc_w: f64,
    pub pack_to_load_dc_w: f64,
    pub pack_export_dc_w: f64,
    /// On-site AC surplus rectified into the pack, W.
    pub ac_surplus_to_pack_ac_w: f64,
    /// Utility AC import rectified into the pack, W.
    pub grid_to_pack_ac_w: f64,
    pub p_inv_ac_w: f64,
    pub cell_net_w: f64,
    pub loss_w: f64,
    /// Original pre-DER cell charge request (W, >= 0) used to recompute
    /// `withhold_dc_w` whenever DER adjusts the plan.
    pub charge_request_dc_w: f64,
    pub withhold_dc_w: f64,
    /// True when the inverter conducted nothing (dead bus or anti-islanding).
    pub offline: bool,
}

impl HybridPlan {
    /// The net AC power the shared inverter injects into the AC bus
    /// (positive = export), the value the IEEE 1547 layer steps on.
    #[must_use]
    pub(crate) fn net_injection_w(&self) -> f64 {
        -self.p_inv_ac_w
    }

    /// Total AC-bus absorption into the pack, W.
    pub(crate) fn ac_to_pack_ac_w(&self) -> f64 {
        self.ac_surplus_to_pack_ac_w + self.grid_to_pack_ac_w
    }
}

/// Resolve one hybrid step into a plan.
///
/// `offline` covers both the dead bus (nothing on the AC bus to exchange
/// with) and the IEEE 1547 anti-islanding cessation (`grid_forming: false`
/// during a utility outage): the inverter extracts no DC and books the
/// available harvest to `der_curtail_dc_w`.
#[expect(
    clippy::too_many_arguments,
    reason = "the pure planner takes every resolved input explicitly so it stays state-free and directly testable"
)]
pub(crate) fn plan_step(
    h_dc_w: f64,
    net_load_w: f64,
    inverter_ac_limit_w: f64,
    eff: HybridEfficiencies,
    cap: PackCapability,
    intent: BatteryIntent,
    allowances: HybridAllowances,
    offline: bool,
) -> HybridPlan {
    let mut plan = HybridPlan {
        h_dc_w,
        ..Default::default()
    };
    if offline {
        plan.offline = true;
        plan.der_curtail_dc_w = h_dc_w;
        return plan;
    }

    let s = inverter_ac_limit_w;
    let s_eff = s.min(allowances.operator_power_limit_w.max(0.0));
    let demand = net_load_w.max(0.0);
    let eta_i = eff.inverter;
    let eta_dc = eff.dc_dc;
    let eta_c = eff.charge;
    let eta_d = eff.discharge;
    let max_charge = cap.max_charge_w.max(0.0);
    let max_discharge = cap.max_discharge_w.max(0.0);

    // The pack's full PV charge capacity and the grid shortfall against the
    // requested target. The net one-way rule fires when rectification is
    // needed: all PV goes to the pack and the grid serves the load, so the
    // inverter never inverts and rectifies at once.
    let pv_charge_dc_full = (max_charge / eta_dc).min(h_dc_w);
    let pv_charge_cell_full = pv_charge_dc_full * eta_dc;
    let ac_surplus_w = (-net_load_w).max(0.0);
    let (charge_target, utility_charge_allowed) = match intent {
        BatteryIntent::Charge { cell_w, allow_grid } => (
            cell_w.max(0.0),
            allow_grid && allowances.grid_charge_allowed,
        ),
        BatteryIntent::SelfConsumption => (
            (pv_charge_cell_full + ac_surplus_w * eta_c).min(max_charge),
            false,
        ),
        BatteryIntent::Discharge { .. } => (0.0, false),
    };
    let ac_need_cell = (charge_target - pv_charge_cell_full).max(0.0);
    let ac_capability_cell = ac_need_cell
        .min((max_charge - pv_charge_cell_full).max(0.0))
        .min(s_eff * eta_c);
    // On-site AC surplus is not utility import. Absorb it first, then use
    // only the utility shortfall against the import allowance. Both legs share
    // one rectification commitment and the shared inverter's AC ceiling.
    let surplus_charge_cell = ac_capability_cell.min(ac_surplus_w * eta_c);
    let utility_charge_cell = if utility_charge_allowed {
        (ac_capability_cell - surplus_charge_cell).min(allowances.grid_charge_ac_w.max(0.0) * eta_c)
    } else {
        0.0
    };
    let ac_charge_cell = surplus_charge_cell + utility_charge_cell;

    if ac_charge_cell > 0.0 {
        plan.pv_to_pack_dc_w = pv_charge_dc_full;
        plan.ac_surplus_to_pack_ac_w = surplus_charge_cell / eta_c;
        plan.grid_to_pack_ac_w = utility_charge_cell / eta_c;
        plan.charge_request_dc_w = charge_target;
        recompute_derived(&mut plan, eff);
        return plan;
    }

    let mut h_rem = h_dc_w;

    // Step 1: PV DC -> shared inverter -> local AC load.
    plan.pv_to_load_dc_w = ((demand.min(s_eff)) / eta_i).min(h_rem);
    h_rem -= plan.pv_to_load_dc_w;
    // Only surplus left after local PV service is a self-consumption charge
    // request. An explicit target already names its request; discharge has no
    // charge request to withhold.
    let charge_request = match intent {
        BatteryIntent::Charge { cell_w, .. } => cell_w.max(0.0),
        BatteryIntent::SelfConsumption => (h_rem * eta_dc).min(max_charge),
        BatteryIntent::Discharge { .. } => 0.0,
    };

    // Resolve the effective charge / discharge request. Self-consumption
    // charges from the PV surplus and discharges the residual load; an
    // explicit request uses its target.
    let (charge_cell, discharge_cell) = match intent {
        BatteryIntent::Charge { cell_w, .. } => (cell_w.max(0.0).min(max_charge), 0.0),
        BatteryIntent::Discharge { cell_w } => (0.0, cell_w.max(0.0).min(max_discharge)),
        BatteryIntent::SelfConsumption => {
            if h_rem > 0.0 {
                (max_charge, 0.0)
            } else if demand > plan.pv_to_load_dc_w * eta_i {
                (0.0, max_discharge)
            } else {
                (0.0, 0.0)
            }
        }
    };

    // Step 2: PV DC -> pack through the DC/DC converter.
    if charge_cell > 0.0 {
        let pv_charge_dc = (charge_cell / eta_dc).min(h_rem);
        plan.pv_to_pack_dc_w = pv_charge_dc;
        h_rem -= pv_charge_dc;
    }

    // Step 3: pack -> residual local AC load (only when not charging).
    if discharge_cell > 0.0 {
        let pv_load_ac = plan.pv_to_load_dc_w * eta_i;
        let residual_ac = (demand - pv_load_ac).max(0.0);
        let headroom_ac = (s_eff - pv_load_ac).max(0.0);
        let pack_to_load_ac = residual_ac.min(headroom_ac).min(discharge_cell * eta_d);
        plan.pack_to_load_dc_w = pack_to_load_ac / eta_d;
    }

    // Step 4: remaining PV DC -> AC export, split into hardware clipping
    // (the shared inverter's AC headroom), operator curtailment (the
    // external PowerLimit below the hardware ceiling) and site curtailment
    // (the site export budget below the operator ceiling).
    let pre_export_ac = plan.pv_to_load_dc_w * eta_i + plan.pack_to_load_dc_w * eta_d;
    let inv_headroom_dc = ((s - pre_export_ac).max(0.0)) / eta_i;
    let pv_hw_dc = h_rem.min(inv_headroom_dc);
    plan.inverter_clip_dc_w = h_rem - pv_hw_dc;
    let ceiling_dc = plan.pv_to_load_dc_w + inv_headroom_dc;
    plan.clipping_recovery_dc_w = (h_dc_w - ceiling_dc).max(0.0).min(plan.pv_to_pack_dc_w);
    let pv_hw_ac = pv_hw_dc * eta_i;
    let op_headroom_ac = (s_eff - pre_export_ac).max(0.0);
    let pv_op_ac = pv_hw_ac.min(op_headroom_ac);
    let pv_op_dc = pv_op_ac / eta_i;
    plan.operator_curtail_dc_w = pv_hw_dc - pv_op_dc;
    let pv_export_ac = pv_op_ac.min(allowances.pv_export_w.max(0.0));
    plan.pv_export_dc_w = pv_export_ac / eta_i;
    plan.site_curtail_dc_w = pv_op_dc - plan.pv_export_dc_w;

    // Step 5: pack -> remaining AC export only for an explicit discharge
    // request, after reserving PV. Self-consumption stops at the local load.
    if matches!(intent, BatteryIntent::Discharge { .. })
        && discharge_cell > plan.pack_to_load_dc_w
        && allowances.battery_export_allowed
        && allowances.grid_export_allowed
    {
        let pre_batt_export_ac = plan.pv_to_load_dc_w * eta_i
            + plan.pv_export_dc_w * eta_i
            + plan.pack_to_load_dc_w * eta_d;
        let headroom_ac = (s_eff - pre_batt_export_ac).max(0.0);
        let batt_export_ac = headroom_ac.min(allowances.battery_export_w.max(0.0));
        let remaining_discharge_cell = discharge_cell - plan.pack_to_load_dc_w;
        plan.pack_export_dc_w = (batt_export_ac / eta_d).min(remaining_discharge_cell);
    }

    plan.charge_request_dc_w = charge_request;
    recompute_derived(&mut plan, eff);
    plan
}

/// Recompute the derived net cell power, net inverter AC power, conversion
/// loss and charge withholding from the plan's physical flows. Called after
/// any flow adjustment so conservation and withholding stay consistent by
/// construction.
pub(crate) fn recompute_derived(plan: &mut HybridPlan, eff: HybridEfficiencies) {
    let eta_i = eff.inverter;
    let eta_dc = eff.dc_dc;
    let eta_c = eff.charge;
    let eta_d = eff.discharge;
    let pv_ac = (plan.pv_to_load_dc_w + plan.pv_export_dc_w) * eta_i;
    let batt_ac = (plan.pack_to_load_dc_w + plan.pack_export_dc_w) * eta_d;
    plan.p_inv_ac_w = plan.ac_to_pack_ac_w() - pv_ac - batt_ac;
    plan.cell_net_w = plan.pv_to_pack_dc_w * eta_dc + plan.ac_to_pack_ac_w() * eta_c
        - plan.pack_to_load_dc_w
        - plan.pack_export_dc_w;
    plan.loss_w = plan.pv_to_load_dc_w * (1.0 - eta_i)
        + plan.pv_export_dc_w * (1.0 - eta_i)
        + plan.pv_to_pack_dc_w * (1.0 - eta_dc)
        + plan.ac_to_pack_ac_w() * (1.0 - eta_c)
        + (plan.pack_to_load_dc_w + plan.pack_export_dc_w) * (1.0 - eta_d);
    // Only accepted charge satisfies a charge request. A discharging plan
    // has declined no charge, so its signed cell power is not withheld charge.
    plan.withhold_dc_w = (plan.charge_request_dc_w - plan.cell_net_w.max(0.0)).max(0.0);
}

/// Apply the IEEE 1547 frequency-droop reference to the plan in reverse
/// priority: a curtailment sheds battery export first, then PV export, then
/// battery discharge to the local load, then PV to the local load. Curtailed
/// PV charges an idle pack with remaining capability before it is booked as
/// lost harvest; a boost adds battery export first, then recovers clipped PV.
///
/// `p_ref_w` is the reference net injection (positive = export) the layer
/// resolved, already bounded by the availability and floor the caller passed.
pub(crate) fn apply_reference(
    plan: &mut HybridPlan,
    p_ref_w: f64,
    net_load_w: f64,
    inverter_ac_limit_w: f64,
    eff: HybridEfficiencies,
    cap: PackCapability,
    allowances: HybridAllowances,
) {
    if plan.offline {
        return;
    }
    let original_charge_request = plan.charge_request_dc_w;
    let s_eff = inverter_ac_limit_w.min(allowances.operator_power_limit_w.max(0.0));
    let eta_i = eff.inverter;
    let eta_d = eff.discharge;
    let delta = p_ref_w - plan.net_injection_w();

    if delta < 0.0 {
        // Shed injection: battery export, then PV export, then battery to
        // load, then PV to load.
        let mut shed = -delta;
        let cut = shed.min(plan.pack_export_dc_w * eta_d);
        plan.pack_export_dc_w -= cut / eta_d;
        shed -= cut;
        if shed > 0.0 {
            let cut = shed.min(plan.pv_export_dc_w * eta_i);
            plan.pv_export_dc_w -= cut / eta_i;
            curtail_pv_or_absorb(&mut *plan, cut / eta_i, eff, cap);
            shed -= cut;
        }
        if shed > 0.0 {
            let cut = shed.min(plan.pack_to_load_dc_w * eta_d);
            plan.pack_to_load_dc_w -= cut / eta_d;
            shed -= cut;
        }
        if shed > 0.0 {
            let cut = shed.min(plan.pv_to_load_dc_w * eta_i);
            plan.pv_to_load_dc_w -= cut / eta_i;
            curtail_pv_or_absorb(&mut *plan, cut / eta_i, eff, cap);
            shed -= cut;
        }
        if shed > 0.0 && cap.max_charge_w > 0.0 {
            // The reference has crossed below zero injection. Reuse the
            // ladder for maximum absorption, then relax an overshooting
            // rectification leg back to the requested import. If even that
            // plan cannot reach the reference, retain the fully shed plan
            // rather than reintroducing export.
            let absorbed = plan_step(
                plan.h_dc_w,
                net_load_w,
                inverter_ac_limit_w,
                eff,
                cap,
                BatteryIntent::Charge {
                    cell_w: cap.max_charge_w,
                    allow_grid: true,
                },
                allowances,
                false,
            );
            if absorbed.net_injection_w() <= p_ref_w {
                let mut absorbed = absorbed;
                if absorbed.net_injection_w() < p_ref_w {
                    apply_reference(
                        &mut absorbed,
                        p_ref_w,
                        net_load_w,
                        inverter_ac_limit_w,
                        eff,
                        cap,
                        allowances,
                    );
                }
                absorbed.charge_request_dc_w = original_charge_request;
                recompute_derived(&mut absorbed, eff);
                *plan = absorbed;
                return;
            }
        }
    } else if delta > 0.0 {
        if plan.cell_net_w > 0.0 {
            // Never superimpose battery discharge on a charging plan. While
            // the reference remains on the import side, ending exactly the
            // requested amount of rectification delivers it directly. Once
            // the reference crosses into export, re-run the existing ladder
            // with discharge intent, then shed any excess in reverse priority.
            if p_ref_w <= 0.0 && plan.ac_to_pack_ac_w() > 0.0 {
                // Reduce utility import first, then on-site AC absorption if
                // the reference falls below the available surplus.
                let target_ac_w = -p_ref_w;
                let surplus_ac_w = plan.ac_surplus_to_pack_ac_w.min(target_ac_w);
                plan.ac_surplus_to_pack_ac_w = surplus_ac_w;
                plan.grid_to_pack_ac_w = target_ac_w - surplus_ac_w;
                recompute_derived(plan, eff);
                return;
            }
            let mut boosted = plan_step(
                plan.h_dc_w,
                net_load_w,
                inverter_ac_limit_w,
                eff,
                cap,
                BatteryIntent::Discharge {
                    cell_w: cap.max_discharge_w.max(0.0),
                },
                allowances,
                false,
            );
            if boosted.net_injection_w() > p_ref_w {
                apply_reference(
                    &mut boosted,
                    p_ref_w,
                    net_load_w,
                    inverter_ac_limit_w,
                    eff,
                    cap,
                    allowances,
                );
            }
            boosted.charge_request_dc_w = original_charge_request;
            recompute_derived(&mut boosted, eff);
            *plan = boosted;
            return;
        }
        // Boost injection: battery export first, then recover clipped PV. The
        // boost stays inside the site and operator budgets, so it cannot
        // over-export past a device, operator or site allowance.
        let inv_headroom_ac = (s_eff - plan.net_injection_w()).max(0.0);
        let add = delta.min(inv_headroom_ac);
        let batt_budget_dc = if allowances.battery_export_allowed && allowances.grid_export_allowed
        {
            ((allowances.battery_export_w.max(0.0) - plan.pack_export_dc_w * eta_d).max(0.0))
                / eta_d
        } else {
            0.0
        };
        let batt_export_headroom =
            (cap.max_discharge_w.max(0.0) - plan.pack_to_load_dc_w - plan.pack_export_dc_w)
                .max(0.0)
                .min(batt_budget_dc);
        let add_batt = add.min(batt_export_headroom * eta_d);
        plan.pack_export_dc_w += add_batt / eta_d;
        let remaining = add - add_batt;
        if remaining > 0.0 {
            let pv_budget_dc =
                ((allowances.pv_export_w.max(0.0) - plan.pv_export_dc_w * eta_i).max(0.0)) / eta_i;
            let recover_dc = (remaining / eta_i)
                .min(plan.inverter_clip_dc_w)
                .min(pv_budget_dc);
            plan.inverter_clip_dc_w -= recover_dc;
            plan.pv_export_dc_w += recover_dc;
        }
    }
    recompute_derived(plan, eff);
}

/// Route PV removed by a DER curtailment into an idle pack, then book only
/// the amount beyond its remaining charge capability as lost harvest.
fn curtail_pv_or_absorb(
    plan: &mut HybridPlan,
    amount_dc_w: f64,
    eff: HybridEfficiencies,
    cap: PackCapability,
) {
    let pack_idle = plan.pack_to_load_dc_w == 0.0 && plan.pack_export_dc_w == 0.0;
    let existing_charge_cell_w =
        plan.pv_to_pack_dc_w * eff.dc_dc + plan.ac_to_pack_ac_w() * eff.charge;
    let charge_headroom_cell_w = if pack_idle {
        (cap.max_charge_w.max(0.0) - existing_charge_cell_w).max(0.0)
    } else {
        0.0
    };
    let absorbed_dc_w = amount_dc_w.min(charge_headroom_cell_w / eff.dc_dc);
    plan.pv_to_pack_dc_w += absorbed_dc_w;
    plan.der_curtail_dc_w += amount_dc_w - absorbed_dc_w;
}

/// Assert the plan's conservation identities, returning the largest residual
/// in W.
#[cfg(test)]
pub(crate) fn conservation_residual_w(plan: &HybridPlan) -> f64 {
    let harvest_residual = plan.h_dc_w
        - (plan.pv_to_load_dc_w
            + plan.pv_to_pack_dc_w
            + plan.pv_export_dc_w
            + plan.inverter_clip_dc_w
            + plan.operator_curtail_dc_w
            + plan.site_curtail_dc_w
            + plan.der_curtail_dc_w);
    let h_used = plan.h_dc_w
        - (plan.inverter_clip_dc_w
            + plan.operator_curtail_dc_w
            + plan.site_curtail_dc_w
            + plan.der_curtail_dc_w);
    let first_law = h_used + plan.p_inv_ac_w - plan.cell_net_w - plan.loss_w;
    harvest_residual.abs().max(first_law.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eff() -> HybridEfficiencies {
        HybridEfficiencies {
            inverter: 0.97,
            dc_dc: 0.99,
            charge: 0.95,
            discharge: 0.95,
        }
    }

    fn cap(charge_w: f64, discharge_w: f64) -> PackCapability {
        PackCapability {
            max_charge_w: charge_w,
            max_discharge_w: discharge_w,
        }
    }

    fn allowances() -> HybridAllowances {
        HybridAllowances {
            pv_export_w: f64::INFINITY,
            battery_export_w: f64::INFINITY,
            operator_power_limit_w: f64::INFINITY,
            battery_export_allowed: true,
            grid_export_allowed: true,
            grid_charge_allowed: true,
            grid_charge_ac_w: f64::INFINITY,
        }
    }

    fn assert_conserved(plan: &HybridPlan) {
        let residual = conservation_residual_w(plan);
        assert!(
            residual < 1e-9,
            "conservation residual {residual:e} W too large: {plan:?}"
        );
        assert!(plan.p_inv_ac_w.is_finite(), "sanity: p_inv_ac finite");
    }

    #[test]
    fn pv_serves_load_then_charges_the_pack() {
        // 8 kW DC PV, 3 kW load, 10 kW inverter, ample pack headroom.
        let plan = plan_step(
            8_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(10_000.0, 10_000.0),
            BatteryIntent::SelfConsumption,
            allowances(),
            false,
        );
        // Load served exactly, the rest charges the pack.
        assert!((plan.pv_to_load_dc_w * eff().inverter - 3_000.0).abs() < 1e-9);
        assert!(plan.pv_to_pack_dc_w > 0.0);
        assert_eq!(plan.pv_export_dc_w, 0.0);
        assert!(plan.cell_net_w > 0.0);
        assert!(
            plan.p_inv_ac_w < 0.0,
            "the hybrid injects to serve the load"
        );
        assert_conserved(&plan);
    }

    #[test]
    fn dc_clipping_recovery_charges_above_the_ac_limit() {
        // 15 kW DC against a 5 kW inverter and a 20 kW pack: the pack accepts
        // the DC above the inverter ceiling, so no PV is clipped.
        let plan = plan_step(
            15_000.0,
            0.0,
            5_000.0,
            eff(),
            cap(20_000.0, 20_000.0),
            BatteryIntent::SelfConsumption,
            allowances(),
            false,
        );
        assert_eq!(
            plan.inverter_clip_dc_w, 0.0,
            "the pack recovers all DC above the AC ceiling"
        );
        assert!(plan.pv_to_pack_dc_w > 5_000.0 / eff().inverter);
        assert_conserved(&plan);
    }

    #[test]
    fn excess_dc_clips_once_the_pack_is_full() {
        // 15 kW DC, 5 kW inverter, 2 kW pack: the load/export ceiling and the
        // pack cap leave the remainder clipped by the inverter.
        let plan = plan_step(
            15_000.0,
            0.0,
            5_000.0,
            eff(),
            cap(2_000.0, 2_000.0),
            BatteryIntent::SelfConsumption,
            allowances(),
            false,
        );
        assert!(plan.inverter_clip_dc_w > 0.0);
        assert!(plan.pv_export_dc_w * eff().inverter <= 5_000.0 + 1e-9);
        assert_conserved(&plan);
    }

    #[test]
    fn grid_charge_routes_all_pv_to_the_pack_net_one_way() {
        // 1 kW PV, 3 kW load, request 4 kW cell charge: the shortfall is
        // rectified and all PV goes to the pack.
        let plan = plan_step(
            1_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(10_000.0, 10_000.0),
            BatteryIntent::Charge {
                cell_w: 4_000.0,
                allow_grid: true,
            },
            allowances(),
            false,
        );
        assert_eq!(plan.pv_to_load_dc_w, 0.0, "no PV inverts while rectifying");
        assert_eq!(plan.pv_export_dc_w, 0.0);
        assert_eq!(plan.pv_to_pack_dc_w, 1_000.0);
        assert!(plan.grid_to_pack_ac_w > 0.0);
        assert!(plan.p_inv_ac_w > 0.0, "the hybrid imports");
        assert_conserved(&plan);
    }

    #[test]
    fn solar_only_charging_never_rectifies() {
        let plan = plan_step(
            1_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(10_000.0, 10_000.0),
            BatteryIntent::Charge {
                cell_w: 4_000.0,
                allow_grid: false,
            },
            allowances(),
            false,
        );
        assert_eq!(plan.grid_to_pack_ac_w, 0.0);
        assert!(plan.withhold_dc_w > 0.0, "the unserved request is withheld");
        assert_conserved(&plan);
    }

    #[test]
    fn self_consumption_deficit_does_not_report_charge_withholding() {
        let plan = plan_step(
            1_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(10_000.0, 10_000.0),
            BatteryIntent::SelfConsumption,
            allowances(),
            false,
        );

        assert!(plan.cell_net_w < 0.0, "the residual load discharges");
        assert_eq!(
            plan.pack_export_dc_w, 0.0,
            "self-consumption balances the local load without exporting the pack: {plan:?}"
        );
        assert_eq!(
            plan.withhold_dc_w, 0.0,
            "PV consumed by the local load was never a charge request: {plan:?}"
        );
        assert_conserved(&plan);
    }

    #[test]
    fn combined_pv_and_grid_commit_withholds_only_beyond_the_pack_cap() {
        // 2 kW PV, pack accepts 3 kW cell, request 5 kW: PV covers 1.98 kW,
        // the grid covers the rest up to the cap, the excess is withheld.
        let plan = plan_step(
            2_000.0,
            0.0,
            10_000.0,
            eff(),
            cap(3_000.0, 3_000.0),
            BatteryIntent::Charge {
                cell_w: 5_000.0,
                allow_grid: true,
            },
            allowances(),
            false,
        );
        assert!((plan.cell_net_w - 3_000.0).abs() < 1e-9);
        assert!((plan.withhold_dc_w - 2_000.0).abs() < 1e-9);
        assert_conserved(&plan);
    }

    #[test]
    fn discharge_serves_load_then_exports() {
        let plan = plan_step(
            0.0,
            3_000.0,
            5_000.0,
            eff(),
            cap(0.0, 10_000.0),
            BatteryIntent::Discharge { cell_w: 10_000.0 },
            allowances(),
            false,
        );
        // Load served from the pack, surplus exported.
        assert!((plan.pack_to_load_dc_w * eff().discharge - 3_000.0).abs() < 1e-9);
        assert!(plan.pack_export_dc_w > 0.0);
        assert!(plan.p_inv_ac_w < 0.0);
        assert_eq!(
            plan.withhold_dc_w, 0.0,
            "discharge is not declined charge: {plan:?}"
        );
        assert_conserved(&plan);
    }

    #[test]
    fn battery_export_rule_blocks_battery_export() {
        let mut allow = allowances();
        allow.battery_export_allowed = false;
        let plan = plan_step(
            0.0,
            0.0,
            5_000.0,
            eff(),
            cap(0.0, 10_000.0),
            BatteryIntent::Discharge { cell_w: 10_000.0 },
            allow,
            false,
        );
        assert_eq!(plan.pack_export_dc_w, 0.0);
        assert_conserved(&plan);
    }

    #[test]
    fn islanded_step_exports_nothing() {
        let mut allow = allowances();
        allow.grid_export_allowed = false;
        allow.pv_export_w = 0.0;
        allow.battery_export_w = 0.0;
        let plan = plan_step(
            8_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(2_000.0, 10_000.0),
            BatteryIntent::SelfConsumption,
            allow,
            false,
        );
        assert_eq!(plan.pv_export_dc_w, 0.0);
        assert_eq!(plan.pack_export_dc_w, 0.0);
        assert!(plan.site_curtail_dc_w > 0.0 || plan.inverter_clip_dc_w > 0.0);
        assert_conserved(&plan);
    }

    #[test]
    fn site_limit_absorbs_surplus_before_curtailing_solar() {
        for (h_dc_w, expect_curtailment) in [(8_000.0, false), (13_000.0, false), (18_000.0, true)]
        {
            let mut allow = allowances();
            allow.pv_export_w = 10_000.0;
            allow.battery_export_w = 0.0;
            let plan = plan_step(
                h_dc_w,
                0.0,
                20_000.0,
                eff(),
                cap(5_000.0, 5_000.0),
                BatteryIntent::SelfConsumption,
                allow,
                false,
            );
            assert!((plan.cell_net_w - 5_000.0).abs() < 1e-9);
            let remaining_dc_w = h_dc_w - 5_000.0 / eff().dc_dc;
            let expected_export_w = (remaining_dc_w * eff().inverter).min(10_000.0);
            assert!((plan.pv_export_dc_w * eff().inverter - expected_export_w).abs() < 1e-9);
            assert_eq!(plan.site_curtail_dc_w > 0.0, expect_curtailment);
            assert_eq!(plan.pack_export_dc_w, 0.0);
            assert_conserved(&plan);
        }
    }

    #[test]
    fn offline_step_extracts_no_dc_and_books_it_to_curtailment() {
        let plan = plan_step(
            8_000.0,
            3_000.0,
            10_000.0,
            eff(),
            cap(10_000.0, 10_000.0),
            BatteryIntent::SelfConsumption,
            allowances(),
            true,
        );
        assert!(plan.offline);
        assert_eq!(plan.p_inv_ac_w, 0.0);
        assert_eq!(plan.cell_net_w, 0.0);
        assert_eq!(plan.der_curtail_dc_w, 8_000.0);
        assert_conserved(&plan);
    }

    #[test]
    fn operator_power_limit_caps_pv_delivery_separately_from_clipping_and_site_curtailment() {
        // 8 kW DC on a 5 kW hardware inverter, 3 kW operator limit, 2 kW site
        // export cap, pack idle: hardware clips above 5 kW AC, operator
        // curtails 5 kW -> 3 kW AC, site curtails 3 kW -> 2 kW AC.
        let mut allow = allowances();
        allow.operator_power_limit_w = 3_000.0;
        allow.pv_export_w = 2_000.0;
        let plan = plan_step(
            8_000.0,
            0.0,
            5_000.0,
            eff(),
            cap(0.0, 0.0),
            BatteryIntent::SelfConsumption,
            allow,
            false,
        );
        let eta_i = eff().inverter;
        assert!(
            (plan.inverter_clip_dc_w - (8_000.0 - 5_000.0 / eta_i)).abs() < 1e-9,
            "hardware clipping stays strictly above the 5 kW rating: {plan:?}"
        );
        assert!(
            (plan.operator_curtail_dc_w - (5_000.0 - 3_000.0) / eta_i).abs() < 1e-9,
            "operator curtailment books the 5 kW -> 3 kW slice: {plan:?}"
        );
        assert!(
            (plan.site_curtail_dc_w - (3_000.0 - 2_000.0) / eta_i).abs() < 1e-9,
            "site curtailment books the 3 kW -> 2 kW slice: {plan:?}"
        );
        assert!((plan.pv_export_dc_w * eta_i - 2_000.0).abs() < 1e-9);
        assert_eq!(plan.der_curtail_dc_w, 0.0);
        assert_conserved(&plan);

        // Local load delivery is also bounded by the operator limit.
        let mut load_allow = allowances();
        load_allow.operator_power_limit_w = 2_000.0;
        let load_plan = plan_step(
            4_000.0,
            3_500.0,
            5_000.0,
            eff(),
            cap(0.0, 0.0),
            BatteryIntent::SelfConsumption,
            load_allow,
            false,
        );
        assert!((load_plan.pv_to_load_dc_w * eta_i - 2_000.0).abs() < 1e-9);
        assert_eq!(load_plan.pv_export_dc_w, 0.0);
        assert_eq!(load_plan.inverter_clip_dc_w, 0.0);
        assert_eq!(load_plan.site_curtail_dc_w, 0.0);
        assert!(
            (load_plan.operator_curtail_dc_w - (4_000.0 - 2_000.0 / eta_i)).abs() < 1e-9,
            "excess PV above operator load ceiling books to operator curtailment: {load_plan:?}"
        );
        assert!((-load_plan.p_inv_ac_w - 2_000.0).abs() < 1e-9);
        assert_conserved(&load_plan);
    }

    #[test]
    fn der_trimming_rectification_updates_cell_power_and_withholding() {
        // Request 5 kW cell charge with 1 kW PV and full pack headroom: the
        // pre-DER plan satisfies the full request (withhold == 0) via PV DC
        // plus utility rectification.
        let capability = cap(5_000.0, 5_000.0);
        let allow = allowances();
        let mut plan = plan_step(
            1_000.0,
            0.0,
            10_000.0,
            eff(),
            capability,
            BatteryIntent::Charge {
                cell_w: 5_000.0,
                allow_grid: true,
            },
            allow,
            false,
        );
        assert!((plan.cell_net_w - 5_000.0).abs() < 1e-9);
        assert_eq!(plan.withhold_dc_w, 0.0);
        assert!(plan.grid_to_pack_ac_w > 1_000.0);

        // Under-frequency DER trims AC absorption to 1 kW (net injection = -1 kW).
        apply_reference(&mut plan, -1_000.0, 0.0, 10_000.0, eff(), capability, allow);
        let expected_cell_w = 1_000.0 * eff().dc_dc + 1_000.0 * eff().charge;
        let expected_withhold_w = 5_000.0 - expected_cell_w;
        assert!(
            (plan.cell_net_w - expected_cell_w).abs() < 1e-9,
            "trimmed cell power mismatch: {plan:?}"
        );
        assert!(
            (plan.withhold_dc_w - expected_withhold_w).abs() < 1e-9,
            "withholding must reflect the DER-trimmed charge request: got {}, expected {}",
            plan.withhold_dc_w,
            expected_withhold_w
        );
        assert_conserved(&plan);
    }

    #[test]
    fn over_frequency_reference_sheds_battery_export_before_pv_export() {
        // A self-consuming hybrid exporting both PV and battery surplus.
        let mut allow = allowances();
        allow.pv_export_w = 10_000.0;
        allow.battery_export_w = 10_000.0;
        let mut plan = plan_step(
            6_000.0,
            0.0,
            20_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            BatteryIntent::Discharge { cell_w: 8_000.0 },
            allow,
            false,
        );
        let pv_export_before = plan.pv_export_dc_w;
        assert!(plan.pack_export_dc_w > 0.0);
        // Ask to shed the whole battery export plus part of the PV export.
        let target = plan.net_injection_w() - (plan.pack_export_dc_w * eff().discharge + 1_000.0);
        apply_reference(
            &mut plan,
            target,
            0.0,
            20_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            allow,
        );
        assert_eq!(
            plan.pack_export_dc_w, 0.0,
            "battery export yields before PV export"
        );
        assert!(plan.pv_export_dc_w > 0.0);
        assert!(plan.pv_export_dc_w <= pv_export_before + 1e-9);
        assert!(
            plan.pv_to_pack_dc_w > 0.0,
            "the idle pack absorbs the curtailed PV before harvest is lost"
        );
        assert_eq!(plan.der_curtail_dc_w, 0.0);
        assert_conserved(&plan);
    }

    #[test]
    fn over_frequency_reference_curtails_pv_beyond_pack_capability() {
        let mut allow = allowances();
        allow.pv_export_w = 10_000.0;
        allow.battery_export_w = 10_000.0;
        let capability = cap(0.0, 10_000.0);
        let mut plan = plan_step(
            6_000.0,
            0.0,
            20_000.0,
            eff(),
            capability,
            BatteryIntent::Discharge { cell_w: 8_000.0 },
            allow,
            false,
        );
        let target = plan.net_injection_w() - (plan.pack_export_dc_w * eff().discharge + 1_000.0);

        apply_reference(&mut plan, target, 0.0, 20_000.0, eff(), capability, allow);

        assert_eq!(plan.pv_to_pack_dc_w, 0.0);
        assert!(plan.der_curtail_dc_w > 0.0);
        assert_conserved(&plan);
    }

    #[test]
    fn under_frequency_reference_adds_battery_export() {
        let mut allow = allowances();
        allow.pv_export_w = 10_000.0;
        allow.battery_export_w = 10_000.0;
        let mut plan = plan_step(
            4_000.0,
            0.0,
            20_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            BatteryIntent::Discharge { cell_w: 0.0 },
            allow,
            false,
        );
        assert_eq!(plan.pack_export_dc_w, 0.0);
        let target = plan.net_injection_w() + 2_000.0;
        apply_reference(
            &mut plan,
            target,
            0.0,
            20_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            allow,
        );
        assert!(plan.pack_export_dc_w > 0.0, "the boost adds battery export");
        assert_conserved(&plan);
    }

    #[test]
    fn under_frequency_reference_never_exports_past_the_site_budget() {
        // A zero-export site: the boost cannot recover clipped PV or add
        // battery export past the budget.
        let mut allow = allowances();
        allow.pv_export_w = 0.0;
        allow.battery_export_w = 0.0;
        let mut plan = plan_step(
            15_000.0,
            0.0,
            5_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            BatteryIntent::Discharge { cell_w: 0.0 },
            allow,
            false,
        );
        assert!(plan.inverter_clip_dc_w > 0.0);
        let target = plan.net_injection_w() + 5_000.0;
        apply_reference(
            &mut plan,
            target,
            0.0,
            20_000.0,
            eff(),
            cap(20_000.0, 10_000.0),
            allow,
        );
        assert_eq!(plan.pv_export_dc_w, 0.0, "the site budget blocks PV export");
        assert_eq!(
            plan.pack_export_dc_w, 0.0,
            "the site budget blocks battery export"
        );
        assert_conserved(&plan);
    }

    #[test]
    fn every_step_conserves_harvest_and_first_law() {
        let caps = [
            cap(0.0, 0.0),
            cap(1_000.0, 1_000.0),
            cap(50_000.0, 50_000.0),
        ];
        let intents = [
            BatteryIntent::SelfConsumption,
            BatteryIntent::Charge {
                cell_w: 3_000.0,
                allow_grid: true,
            },
            BatteryIntent::Discharge { cell_w: 3_000.0 },
        ];
        for h in [0.0, 1_000.0, 8_000.0, 40_000.0] {
            for load in [-2_000.0, 0.0, 3_000.0, 20_000.0] {
                for c in caps {
                    for intent in intents {
                        for allow in [
                            allowances(),
                            HybridAllowances {
                                pv_export_w: f64::INFINITY,
                                battery_export_w: f64::INFINITY,
                                operator_power_limit_w: 2_000.0,
                                battery_export_allowed: true,
                                grid_export_allowed: true,
                                grid_charge_allowed: true,
                                grid_charge_ac_w: f64::INFINITY,
                            },
                            HybridAllowances {
                                pv_export_w: 0.0,
                                battery_export_w: 0.0,
                                operator_power_limit_w: f64::INFINITY,
                                battery_export_allowed: false,
                                grid_export_allowed: false,
                                grid_charge_allowed: false,
                                grid_charge_ac_w: f64::INFINITY,
                            },
                        ] {
                            let s_eff = 5_000.0_f64.min(allow.operator_power_limit_w);
                            let plan = plan_step(h, load, 5_000.0, eff(), c, intent, allow, false);
                            assert_conserved(&plan);
                            assert!(
                                plan.p_inv_ac_w.abs() <= s_eff + 1e-9,
                                "shared inverter exceeds {s_eff} W: {plan:?}"
                            );
                            // The controller's documented contract bounds its
                            // reference to the caller's availability/floor,
                            // both capped by the effective shared inverter limit.
                            for p_ref_w in [-s_eff, 0.0, s_eff] {
                                let mut adjusted = plan;
                                apply_reference(
                                    &mut adjusted,
                                    p_ref_w,
                                    load,
                                    5_000.0,
                                    eff(),
                                    c,
                                    allow,
                                );
                                assert_conserved(&adjusted);
                                assert!(
                                    adjusted.p_inv_ac_w.abs() <= s_eff + 1e-9,
                                    "DER reference exceeds {s_eff} W: {adjusted:?}"
                                );
                                assert!(
                                    adjusted.ac_to_pack_ac_w() == 0.0
                                        || adjusted.pack_to_load_dc_w + adjusted.pack_export_dc_w
                                            == 0.0,
                                    "rectification overlaps battery discharge: {adjusted:?}"
                                );
                                let expected_withhold = (plan.charge_request_dc_w
                                    - adjusted.cell_net_w.max(0.0))
                                .max(0.0);
                                assert!(
                                    (adjusted.withhold_dc_w - expected_withhold).abs() < 1e-9,
                                    "withholding must stay consistent after DER adjustment: \
                                     got {}, expected {} in {adjusted:?}",
                                    adjusted.withhold_dc_w,
                                    expected_withhold
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
