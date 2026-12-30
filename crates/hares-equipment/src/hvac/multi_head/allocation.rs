//! Head coil-capacity allocation policies for the composite multi-head model.
//!
//! All three policies satisfy `0 <= Q_del_i <= Q_cap_i` and
//! `sum(Q_del_i) == min(sum(Q_cap_i), available_w)` for active heads. The
//! hot-path entry [`allocate_in_place`] writes into pre-allocated slices so a
//! steady-state step allocates nothing.

use hares_types::ZoneId;

use super::config::CapacityAllocationPolicy;

/// Allocate available capacity across requesting heads.
///
/// `capacities` are the per-head pre-limit coil requests in canonical head
/// order; `available_w` is the total outdoor capacity deliverable to the heads
/// after piping and external limits. `priorities` are the heads' configured
/// allocation priorities (lower first), `zones` and `head_ids` break ties.
/// Results are written into `out` (same length as `capacities`), and
/// `scratch_order` (same length) is reused as the sort index buffer.
#[expect(
    clippy::too_many_arguments,
    reason = "hot-path allocator takes pre-allocated scratch and per-head metadata slices to stay allocation-free"
)]
pub fn allocate_in_place(
    policy: CapacityAllocationPolicy,
    capacities: &[f64],
    available_w: f64,
    priorities: &[Option<u32>],
    zones: &[ZoneId],
    head_ids: &[String],
    out: &mut [f64],
    scratch_order: &mut [usize],
) {
    debug_assert_eq!(capacities.len(), out.len());
    debug_assert_eq!(capacities.len(), scratch_order.len());
    for value in out.iter_mut() {
        *value = 0.0;
    }
    let total_request: f64 = capacities.iter().filter(|value| **value > 0.0).sum();
    if !available_w.is_finite() || available_w <= 0.0 || total_request <= 0.0 {
        return;
    }
    let deliverable = available_w.min(total_request);
    if deliverable >= total_request {
        for (slot, &request) in out.iter_mut().zip(capacities) {
            *slot = request.max(0.0);
        }
        return;
    }
    match policy {
        CapacityAllocationPolicy::WaterFilling => {
            water_filling_into(capacities, deliverable, out, scratch_order);
        }
        CapacityAllocationPolicy::ProRata => {
            let scale = deliverable / total_request;
            let mut last_active = None;
            for (index, (&request, slot)) in capacities.iter().zip(out.iter_mut()).enumerate() {
                if request > 0.0 {
                    *slot = request * scale;
                    last_active = Some(index);
                }
            }
            if let Some(last) = last_active {
                let assigned_without_last: f64 = out
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != last)
                    .map(|(_, value)| *value)
                    .sum();
                out[last] = (deliverable - assigned_without_last).clamp(0.0, capacities[last]);
            }
        }
        CapacityAllocationPolicy::PriorityOrder => {
            for (order_slot, index) in scratch_order.iter_mut().enumerate() {
                *index = order_slot;
            }
            scratch_order.sort_unstable_by(|&a, &b| {
                let prio_a = priorities.get(a).copied().flatten().unwrap_or(u32::MAX);
                let prio_b = priorities.get(b).copied().flatten().unwrap_or(u32::MAX);
                prio_a
                    .cmp(&prio_b)
                    .then_with(|| zones[a].cmp(&zones[b]))
                    .then_with(|| head_ids[a].cmp(&head_ids[b]))
            });
            let mut remaining = deliverable;
            for &index in scratch_order.iter() {
                let request = capacities[index].max(0.0);
                if request <= 0.0 || remaining <= 0.0 {
                    out[index] = 0.0;
                    continue;
                }
                let share = request.min(remaining);
                out[index] = share;
                remaining -= share;
            }
            // Exact conservation on the last positive allocation.
            let last_active = scratch_order
                .iter()
                .rev()
                .copied()
                .find(|&index| out[index] > 0.0);
            if let Some(last) = last_active {
                let assigned_without_last: f64 = out
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != last)
                    .map(|(_, value)| *value)
                    .sum();
                out[last] = (deliverable - assigned_without_last).clamp(0.0, capacities[last]);
            }
        }
    }
}

/// Water-filling (EnergyPlus `LimitCoilCapacity`) allocation into `out`.
fn water_filling_into(
    capacities: &[f64],
    deliverable: f64,
    out: &mut [f64],
    scratch_order: &mut [usize],
) {
    let mut active = 0usize;
    for (slot, index) in scratch_order.iter_mut().enumerate() {
        *index = slot;
        if capacities[slot] > 0.0 {
            active += 1;
        }
    }
    scratch_order.sort_unstable_by(|&a, &b| {
        capacities[a]
            .partial_cmp(&capacities[b])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(&b))
    });
    let mut prefix = 0.0;
    let mut remaining_count = active;
    let mut level = 0.0;
    for &index in scratch_order.iter() {
        if capacities[index] <= 0.0 {
            continue;
        }
        if remaining_count == 0 {
            break;
        }
        let candidate = (deliverable - prefix) / remaining_count as f64;
        if candidate <= capacities[index] {
            level = candidate.max(0.0);
            break;
        }
        prefix += capacities[index];
        remaining_count -= 1;
        level = capacities[index];
    }
    let mut last_active = None;
    for (index, (&request, slot)) in capacities.iter().zip(out.iter_mut()).enumerate() {
        if request > 0.0 {
            *slot = request.min(level).max(0.0);
            last_active = Some(index);
        }
    }
    if let Some(last) = last_active {
        let assigned_without_last: f64 = out
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != last)
            .map(|(_, value)| *value)
            .sum();
        out[last] = (deliverable - assigned_without_last).clamp(0.0, capacities[last]);
    }
}

/// Pure convenience wrapper for tests and inspection.
#[must_use]
pub fn water_filling(capacities: &[f64], available_w: f64) -> Vec<f64> {
    let mut out = vec![0.0; capacities.len()];
    let mut order: Vec<usize> = (0..capacities.len()).collect();
    allocate_in_place(
        CapacityAllocationPolicy::WaterFilling,
        capacities,
        available_w,
        &[],
        &[],
        &[],
        &mut out,
        &mut order,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn water_filling_matches_the_locked_witnesses() {
        let capacities = [1000.0, 2000.0, 3000.0, 4000.0];
        assert_eq!(
            water_filling(&capacities, 7000.0),
            vec![1000.0, 2000.0, 2000.0, 2000.0]
        );
        assert_eq!(
            water_filling(&capacities, 9000.0),
            vec![1000.0, 2000.0, 3000.0, 3000.0]
        );
    }

    #[test]
    fn priority_order_and_pro_rata_conserve_capacity_without_overdelivery() {
        let capacities = [1000.0, 2000.0, 3000.0, 4000.0];
        let priorities = [Some(2), None, Some(0), Some(1)];
        let zones = [ZoneId(1), ZoneId(2), ZoneId(3), ZoneId(4)];
        let ids: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let mut out = [0.0; 4];
        let mut order = [0usize; 4];
        allocate_in_place(
            CapacityAllocationPolicy::PriorityOrder,
            &capacities,
            5500.0,
            &priorities,
            &zones,
            &ids,
            &mut out,
            &mut order,
        );
        // Priorities: head 2 (prio 0) gets 3000, head 3 (prio 1) gets 2500,
        // head 0 (prio 2) and head 1 (None) get nothing.
        assert_eq!(out, [0.0, 0.0, 3000.0, 2500.0]);

        allocate_in_place(
            CapacityAllocationPolicy::ProRata,
            &capacities,
            5000.0,
            &priorities,
            &zones,
            &ids,
            &mut out,
            &mut order,
        );
        assert!((out.iter().sum::<f64>() - 5000.0).abs() < 1e-12);
        for (allocated, request) in out.iter().zip(capacities) {
            assert!(*allocated >= 0.0 && *allocated <= request);
        }
        assert_eq!(out, [500.0, 1000.0, 1500.0, 2000.0]);
    }
}
