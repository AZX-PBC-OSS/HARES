//! Sequential HVAC load allocation.
//!
//! A `(zone, axis)` served by more than one real space-conditioning system,
//! or by a single system that declares only part of its axis load, is planned
//! here. The roster-freeze build validates the aggregate declared fraction,
//! orders the members by their HPXML source rank, and precomputes each
//! member's sequential share together with the virtual residual share. The
//! step pipeline's remaining-load cascade reads the plan to dispatch a
//! per-member `IdealCapacity` request and to inject the availability-gated
//! residual.
//!
//! A heat pump's separate HPXML backup heating system serves the primary's
//! load only as a fallback, so its declared fraction never counts toward the
//! non-backup aggregate. It stays a group member at a zero share, which holds
//! it off instead of letting it run alongside the primary. Separate-backup
//! graph resolution is unmodeled and outside this allocator's scope.
//!
//! A unit that serves both axes (the ideal fallback) joins each non-bypassed
//! heating or cooling group, each with its own share. At most one of the
//! two is active on a step: the group leg solves the unit's committed ideal
//! target and only the matching axis steps it, so the unit is never stepped
//! twice and never allocated on the axis it is not serving.
//!
//! The plan is roster-derived state: it is rebuilt at every roster freeze and
//! re-applied to the equipment after a checkpoint restore, never serialized.

use hares_equipment::{Equipment, EquipmentZoneBindings};
use hares_physics::constants::{
    CP_DRY_AIR_KJ_KG_K, CP_WATER_VAPOUR_KJ_KG_K, KJ_TO_J, LATENT_HEAT_VAPORISATION_0C_J_KG,
};
use hares_physics::psychrometrics::{humidity_ratio_from_tdp, saturation_pressure_pa};
use hares_types::{HaresError, ThermalCategory, ThermostatAxis, ZoneId};

use super::Result;

/// The largest `(zone, axis)` aggregate declared fraction the plan accepts:
/// a hair above `1.0` so per-system rounding in an HPXML document does not
/// reject a legitimate full-service composition, but any real over-declaration
/// fails closed.
const AGGREGATE_FRACTION_MAX: f64 = 1.01;

/// `round5(x) = (x * 1e5).round() / 1e5`: the fixed-point rounding the plan's
/// shares use so a member's request is timestep-invariant.
fn round5(x: f64) -> f64 {
    (x * 1e5).round() / 1e5
}

/// Supply-air temperature of the virtual ideal cooling coil [C], matching
/// OpenStudio-HPXML's ideal air system supply temperature.
const RESIDUAL_IDEAL_COOLING_SUPPLY_TEMP_C: f64 = 10.0;

/// Smallest zone-to-supply temperature difference the ideal cooling coil
/// treats as a live load [K], matching EnergyPlus `HVAC::SmallTempDiff`.
const RESIDUAL_IDEAL_MIN_DELTA_T_C: f64 = 1e-5;

/// Split a signed residual ideal cooling request [W] into delivered sensible
/// and latent power [W] using the `10 C` supply-air condensation model.
///
/// A non-finite request fails closed to no delivery. Heating or zero returns
/// the request unchanged with zero latent. Active cooling requires a finite
/// zone temperature, humidity ratio, and positive pressure, a zone warmer than
/// the `10 C` supply air by more than [`RESIDUAL_IDEAL_MIN_DELTA_T_C`]. Invalid
/// zone state suppresses both sensible and latent delivery; dry air and
/// unphysical supply saturation deliver sensible cooling without condensation.
/// The latent result is derived from the same supply mass flow and latent heat
/// of vaporisation constant the moisture balance uses, so the thermal and
/// humidity ports stay exactly consistent.
pub(crate) fn residual_ideal_cooling_delivery(
    q_residual_sens_w: f64,
    zone_temp_c: f64,
    zone_humidity_ratio: f64,
    pressure_pa: f64,
) -> (f64, f64) {
    if !q_residual_sens_w.is_finite() {
        return (0.0, 0.0);
    }
    if q_residual_sens_w >= 0.0 {
        return (q_residual_sens_w, 0.0);
    }
    if !zone_temp_c.is_finite()
        || !zone_humidity_ratio.is_finite()
        || !pressure_pa.is_finite()
        || pressure_pa <= 0.0
    {
        return (0.0, 0.0);
    }
    let delta_t_c = zone_temp_c - RESIDUAL_IDEAL_COOLING_SUPPLY_TEMP_C;
    if delta_t_c <= RESIDUAL_IDEAL_MIN_DELTA_T_C {
        return (0.0, 0.0);
    }
    if zone_humidity_ratio <= 0.0 {
        return (q_residual_sens_w, 0.0);
    }
    let p_ws = saturation_pressure_pa(RESIDUAL_IDEAL_COOLING_SUPPLY_TEMP_C);
    if !p_ws.is_finite() || pressure_pa <= p_ws {
        return (q_residual_sens_w, 0.0);
    }
    let w_sat_supply = humidity_ratio_from_tdp(RESIDUAL_IDEAL_COOLING_SUPPLY_TEMP_C, pressure_pa);
    if !w_sat_supply.is_finite() || zone_humidity_ratio <= w_sat_supply {
        return (q_residual_sens_w, 0.0);
    }
    let cp_moist_j_kg_k =
        (CP_DRY_AIR_KJ_KG_K + zone_humidity_ratio * CP_WATER_VAPOUR_KJ_KG_K) * KJ_TO_J;
    let supply_mass_flow_kg_s = (-q_residual_sens_w) / (cp_moist_j_kg_k * delta_t_c);
    let q_latent_w = -supply_mass_flow_kg_s
        * (zone_humidity_ratio - w_sat_supply)
        * LATENT_HEAT_VAPORISATION_0C_J_KG;
    if !q_latent_w.is_finite() {
        return (q_residual_sens_w, 0.0);
    }
    (q_residual_sens_w, q_latent_w.min(0.0))
}

/// The two space-conditioning axes a sequential group can serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    Heating,
    Cooling,
}

impl Axis {
    fn label(self) -> &'static str {
        match self {
            Self::Heating => "heating",
            Self::Cooling => "cooling",
        }
    }

    fn category(self) -> ThermalCategory {
        match self {
            Self::Heating => ThermalCategory::HvacHeating,
            Self::Cooling => ThermalCategory::HvacCooling,
        }
    }
}

/// One `(zone, axis)` group of real HVAC units that share a load.
#[derive(Debug)]
pub(crate) struct SequentialHvacGroup {
    /// The served zone.
    pub zone: ZoneId,
    /// The thermal category the members deliver into.
    pub axis_category: ThermalCategory,
    /// Member equipment indices in sequence order (HPXML rank, then stable
    /// roster order).
    pub members: Vec<usize>,
    /// The virtual residual's share of the solved load:
    /// `round5(1.0 - F)` for `0 < F < 1.0`, else `0.0`.
    pub residual_share: f64,
    /// The real systems' share of the solved load: `F` for `0 < F < 1.0`,
    /// else `1.0`.
    pub real_load_scale: f64,
}

/// One equipment's membership in a sequential group: which group, and the
/// unit's share of that group's real load. A single-axis unit has one; a unit
/// serving both axes has one per axis group.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SequentialMembership {
    /// The group index into [`SequentialHvacPlan::groups`].
    pub group: usize,
    /// The unit's share of the group's real load.
    pub share: f64,
}

/// An equipment's initial sequential request scale on each thermostat axis.
/// A unit outside a group keeps the legacy scale of one on that axis.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SequentialDeliveryScales {
    pub heating: f64,
    pub cooling: f64,
}

impl SequentialDeliveryScales {
    /// The axis a signed ideal-capacity solve can deliver on. A zero solve has
    /// no delivery, so either axis's scale produces the same zero request.
    pub(crate) fn for_solved_capacity(self, solved_capacity_w: f64) -> f64 {
        if solved_capacity_w >= 0.0 {
            self.heating
        } else {
            self.cooling
        }
    }
}

/// The roster-frozen sequential-allocation plan.
#[derive(Debug, Default)]
pub(crate) struct SequentialHvacPlan {
    /// The sequential groups, in first-seen `(zone, axis)` order except that
    /// cooling precedes heating on zones with an overlapping crankcase
    /// companion pair.
    pub groups: Vec<SequentialHvacGroup>,
    /// Per equipment index: the memberships (one for a single-axis unit, up
    /// to two for a unit serving both axes), empty for a unit outside the plan (the
    /// fast-path bypass included).
    membership: Vec<Vec<SequentialMembership>>,
}

impl SequentialHvacPlan {
    /// The first group an equipment index belongs to, or `None`. Used only as
    /// the "is this unit in the plan" test; the cascade reads
    /// [`Self::memberships`] for the groups to run.
    pub(crate) fn group_of(&self, idx: usize) -> Option<usize> {
        self.memberships(idx).first().map(|m| m.group)
    }

    /// Every group membership of an equipment index, in group order.
    pub(crate) fn memberships(&self, idx: usize) -> &[SequentialMembership] {
        self.membership.get(idx).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The equipment's sequential share in `group_index`, or `0.0` when it is
    /// not a member of that group.
    pub(crate) fn share_in(&self, idx: usize, group_index: usize) -> f64 {
        self.memberships(idx)
            .iter()
            .find(|m| m.group == group_index)
            .map_or(0.0, |m| m.share)
    }

    /// The scale the solver-feedback delivery predicate applies on one axis:
    /// `real_load_scale * share`, else `1.0` when the unit is outside that
    /// axis's plan. Keeping the axes separate is necessary for a dual-axis
    /// unit whose inactive or zero-share axis must not hide a real call on the
    /// other axis.
    fn delivery_scale(&self, idx: usize, axis_category: ThermalCategory) -> f64 {
        self.memberships(idx)
            .iter()
            .find(|m| self.groups[m.group].axis_category == axis_category)
            .map_or(1.0, |m| self.groups[m.group].real_load_scale * m.share)
    }

    /// The per-equipment delivery scales, indexed by equipment position and
    /// split by thermostat axis. Handed to the solver-feedback actor at roster
    /// freeze so its per-step predicate reads a plain slice instead of
    /// borrowing the plan.
    pub(crate) fn delivery_scales(&self, count: usize) -> Vec<SequentialDeliveryScales> {
        (0..count)
            .map(|idx| SequentialDeliveryScales {
                heating: self.delivery_scale(idx, ThermalCategory::HvacHeating),
                cooling: self.delivery_scale(idx, ThermalCategory::HvacCooling),
            })
            .collect()
    }
}

/// A candidate member of one axis's grouping, before grouping by zone.
#[derive(Clone, Copy)]
struct Candidate {
    idx: usize,
    zone: ZoneId,
    fraction: f64,
    rank: Option<u32>,
}

/// Build and validate the sequential-allocation plan from the live roster.
///
/// Fails closed (`HaresError::Dwelling`, the configuration/construction
/// variant) when a `(zone, axis)` aggregate declared fraction exceeds
/// [`AGGREGATE_FRACTION_MAX`], naming the zone, axis, sum, and participating
/// systems. A `(1.0, AGGREGATE_FRACTION_MAX]` sum is accepted without
/// clamping. A heat pump's separate backup heating system contributes nothing
/// to the aggregate and is held at a zero share. A single member with
/// `F >= 1.0` is left out of the plan entirely so it executes the legacy
/// dispatch path; exactly `F == 1.0` preserves the legacy output bit-for-bit.
///
/// A unit serving both axes (the ideal fallback) is a candidate of both the
/// heating and the cooling grouping. Its share in each non-bypassed group is
/// computed from that group's own composition. On `cooling_first_zones`, a
/// zone carrying an overlapping crankcase companion pair, the cooling group
/// precedes the heating group in the plan and in each dual-axis member's
/// membership order.
pub(crate) fn build(
    equipment: &[&dyn Equipment],
    cooling_first_zones: &[ZoneId],
) -> Result<SequentialHvacPlan> {
    let mut heating: Vec<Candidate> = Vec::new();
    let mut cooling: Vec<Candidate> = Vec::new();
    // Multi-zone HVAC systems are excluded from the sequential groups: each
    // head zone is served exclusively by the composite in v1, so its
    // sequential scale is 1.0 by construction. Record every bound zone and
    // every other space-conditioning candidate so the roster-freeze guard
    // fails closed on a shared zone or a non-identity scale below.
    let mut multi_zone_hvac: Vec<(usize, Vec<ZoneId>)> = Vec::new();
    let mut conditioning_zones: Vec<(usize, ZoneId)> = Vec::new();
    for (idx, eq) in equipment.iter().enumerate() {
        let binding = eq.zone_bindings();
        let bound_zones: Vec<ZoneId> = match binding {
            EquipmentZoneBindings::Many(zones) => zones.to_vec(),
            _ => Vec::new(),
        };
        let axes = eq.thermostat_axes();
        let is_multi_zone = axes.is_some() && !bound_zones.is_empty();
        if is_multi_zone {
            multi_zone_hvac.push((idx, bound_zones.clone()));
        }
        let Some(fraction) = eq.hvac_load_fraction() else {
            continue;
        };
        let Some(axes) = axes else {
            continue;
        };
        if is_multi_zone {
            for &zone in &bound_zones {
                conditioning_zones.push((idx, zone));
            }
            continue;
        }
        if let Some(zone) = eq.descriptor().zone {
            conditioning_zones.push((idx, zone));
        }
        // A heat pump's separate backup serves the primary's load as a
        // fallback, not the zone directly: its declared fraction does not
        // count toward the non-backup aggregate, so it never over-declares the
        // axis. It stays a group member at a zero share so the cascade holds it
        // off instead of letting it run alongside the primary. Separate-backup
        // graph resolution is unmodeled and outside this allocator's scope.
        let fraction = if eq.hvac_is_backup() { 0.0 } else { fraction };
        let Some(zone) = eq.descriptor().zone else {
            continue;
        };
        if !fraction.is_finite() {
            return Err(HaresError::Dwelling(format!(
                "zone {}: system '{}' declares a non-finite load fraction {fraction}",
                zone.0,
                eq.descriptor().name
            )));
        }
        if axes.serves(ThermostatAxis::Heating) {
            heating.push(Candidate {
                idx,
                zone,
                fraction,
                rank: eq.hvac_sequence_rank_for(ThermostatAxis::Heating),
            });
        }
        if axes.serves(ThermostatAxis::Cooling) {
            cooling.push(Candidate {
                idx,
                zone,
                fraction,
                rank: eq.hvac_sequence_rank_for(ThermostatAxis::Cooling),
            });
        }
    }
    for (multi_idx, bound_zones) in &multi_zone_hvac {
        let name = &equipment[*multi_idx].descriptor().name;
        for &zone in bound_zones {
            if conditioning_zones
                .iter()
                .any(|(other_idx, other_zone)| other_idx != multi_idx && *other_zone == zone)
            {
                return Err(HaresError::Dwelling(format!(
                    "zone {}: multi-zone HVAC '{name}' shares a zone with another \
                     space-conditioning system",
                    zone.0
                )));
            }
        }
    }

    let mut plan = SequentialHvacPlan {
        groups: Vec::new(),
        membership: vec![Vec::new(); equipment.len()],
    };
    add_axis_groups(&mut plan, heating, Axis::Heating, equipment)?;
    add_axis_groups(&mut plan, cooling, Axis::Cooling, equipment)?;
    reorder_cooling_first(&mut plan, cooling_first_zones);
    let scales = plan.delivery_scales(equipment.len());
    for (idx, eq) in equipment.iter().enumerate() {
        let multi_zone_scale_required = eq.has_multiple_ideal_targets()
            || matches!(eq.zone_bindings(), EquipmentZoneBindings::Many(zones) if !zones.is_empty());
        if multi_zone_scale_required && (scales[idx].heating != 1.0 || scales[idx].cooling != 1.0) {
            return Err(HaresError::Dwelling(format!(
                "multi-zone HVAC '{}' received a non-identity sequential delivery scale \
                 (heating {}, cooling {})",
                eq.descriptor().name,
                scales[idx].heating,
                scales[idx].cooling
            )));
        }
    }
    Ok(plan)
}

/// Moves a cooling group ahead of its zone's heating group on each zone that
/// carries an overlapping crankcase companion pair, updating every
/// membership's group index and per-equipment membership order. Zones with no
/// overlapping pair keep the original group order exactly.
fn reorder_cooling_first(plan: &mut SequentialHvacPlan, cooling_first_zones: &[ZoneId]) {
    if cooling_first_zones.is_empty() || plan.groups.is_empty() {
        return;
    }
    let old_groups = std::mem::take(&mut plan.groups);
    let mut order = Vec::with_capacity(old_groups.len());
    let mut placed = vec![false; old_groups.len()];
    let mut old_to_new = vec![usize::MAX; old_groups.len()];
    for (old_idx, group) in old_groups.iter().enumerate() {
        if placed[old_idx] {
            continue;
        }
        if group.axis_category == ThermalCategory::HvacHeating
            && cooling_first_zones.contains(&group.zone)
            && let Some(cooling_idx) = old_groups.iter().position(|candidate| {
                candidate.axis_category == ThermalCategory::HvacCooling
                    && candidate.zone == group.zone
            })
            && !placed[cooling_idx]
        {
            placed[cooling_idx] = true;
            old_to_new[cooling_idx] = order.len();
            order.push(cooling_idx);
        }
        placed[old_idx] = true;
        old_to_new[old_idx] = order.len();
        order.push(old_idx);
    }
    let mut old_groups: Vec<Option<SequentialHvacGroup>> =
        old_groups.into_iter().map(Some).collect();
    plan.groups = order
        .into_iter()
        .map(|old_idx| {
            old_groups[old_idx]
                .take()
                .expect("each old group is placed exactly once")
        })
        .collect();
    for memberships in &mut plan.membership {
        for membership in memberships.iter_mut() {
            membership.group = old_to_new[membership.group];
        }
        memberships.sort_by_key(|membership| membership.group);
    }
}

/// Group one axis's candidates by zone, validate each zone's aggregate, and
/// append the resulting groups to `plan`.
fn add_axis_groups(
    plan: &mut SequentialHvacPlan,
    candidates: Vec<Candidate>,
    axis: Axis,
    equipment: &[&dyn Equipment],
) -> Result<()> {
    // Group by zone, preserving first-seen order.
    let mut zones: Vec<ZoneId> = Vec::new();
    let mut buckets: Vec<Vec<Candidate>> = Vec::new();
    for cand in candidates {
        match zones.iter().position(|z| *z == cand.zone) {
            Some(pos) => buckets[pos].push(cand),
            None => {
                zones.push(cand.zone);
                buckets.push(vec![cand]);
            }
        }
    }

    for (zone, mut members) in zones.into_iter().zip(buckets) {
        // HPXML source rank first, then stable roster order (programmatic
        // members keep their insertion order after ranked members).
        members.sort_by_key(|c| c.rank.unwrap_or(u32::MAX));
        let total: f64 = members.iter().map(|c| c.fraction).sum();
        if total > AGGREGATE_FRACTION_MAX {
            let names: Vec<&str> = members
                .iter()
                .map(|c| equipment[c.idx].descriptor().name.as_str())
                .collect();
            return Err(HaresError::Dwelling(format!(
                "zone {} {}: aggregate declared load fraction {total} exceeds the \
                 maximum {AGGREGATE_FRACTION_MAX} across systems [{}]",
                zone.0,
                axis.label(),
                names.join(", ")
            )));
        }
        // The fast-path bypass: one full-fraction system keeps the untouched
        // legacy path and creates no group.
        if members.len() == 1 && total >= 1.0 {
            continue;
        }
        let (residual_share, real_load_scale) = if total < 1.0 {
            (round5(1.0 - total), total)
        } else {
            (0.0, 1.0)
        };
        let mut remainder = if total < 1.0 { total } else { 1.0 };
        let group_index = plan.groups.len();
        let mut member_indices = Vec::with_capacity(members.len());
        for cand in &members {
            let share = if remainder > 0.0 {
                round5((cand.fraction / remainder).min(1.0))
            } else {
                0.0
            };
            remainder -= cand.fraction;
            plan.membership[cand.idx].push(SequentialMembership {
                group: group_index,
                share,
            });
            member_indices.push(cand.idx);
        }
        plan.groups.push(SequentialHvacGroup {
            zone,
            axis_category: axis.category(),
            members: member_indices,
            residual_share,
            real_load_scale,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_equipment::{ElectricBaseboardConfig, Equipment, EquipmentConfig, EquipmentRegistry};
    use hares_types::{
        CoreCapabilities, CoreOutput, EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId,
        ExecutionStage, FuelType, OperatingMode, PortDeclaration, PortSlots, Telemetry,
        ThermostatAxes,
    };

    /// A minimal multi-zone HVAC stand-in for the roster-freeze guard tests.
    struct MultiZoneMock {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        bound_zones: Vec<ZoneId>,
        single_zone: Option<ZoneId>,
        fraction: f64,
        axes: ThermostatAxes,
        multi_target: bool,
    }

    impl MultiZoneMock {
        fn many(name: &str, zones: Vec<ZoneId>, fraction: f64) -> Box<dyn Equipment> {
            Box::new(Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(90),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: std::borrow::Cow::Borrowed("MultiZoneMock"),
                    zone: None,
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: hares_types::ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                bound_zones: zones,
                single_zone: None,
                fraction,
                axes: ThermostatAxes::Both,
                multi_target: true,
            })
        }

        fn single_multi_target(name: &str, zone: ZoneId, fraction: f64) -> Box<dyn Equipment> {
            // A single-zone binding exercises the non-identity scale guard
            // without tripping the multi-zone sharing guard.
            Box::new(Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(91),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: std::borrow::Cow::Borrowed("MultiZoneMock"),
                    zone: Some(zone),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: hares_types::ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                bound_zones: vec![zone],
                single_zone: Some(zone),
                fraction,
                axes: ThermostatAxes::Both,
                multi_target: true,
            })
        }
    }

    impl Equipment for MultiZoneMock {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.descriptor.id = id;
            Ok(())
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
            OperatingMode::Off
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

        fn apply_signal(
            &mut self,
            _signal: &hares_types::ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn thermostat_axes(&self) -> Option<ThermostatAxes> {
            Some(self.axes)
        }

        fn hvac_load_fraction(&self) -> Option<f64> {
            Some(self.fraction)
        }

        fn zone_bindings(&self) -> EquipmentZoneBindings<'_> {
            match self.single_zone {
                Some(zone) => EquipmentZoneBindings::Single(zone),
                None => EquipmentZoneBindings::Many(&self.bound_zones),
            }
        }

        fn has_multiple_ideal_targets(&self) -> bool {
            self.multi_target
        }
    }

    /// A single-zone electric baseboard carrying `fraction` and `rank`.
    fn baseboard(name: &str, fraction: f64, rank: Option<u32>) -> Box<dyn Equipment> {
        baseboard_with_backup(name, fraction, rank, false)
    }

    /// A single-zone electric baseboard with the HPXML separate-backup marker.
    fn baseboard_with_backup(
        name: &str,
        fraction: f64,
        rank: Option<u32>,
        backup: bool,
    ) -> Box<dyn Equipment> {
        let mut cfg = EquipmentConfig::from_typed(
            name.to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w: 5_000.0,
                eir: 1.0,
                fraction_load_served: Some(fraction),
                ..ElectricBaseboardConfig::default()
            },
        )
        .expect("the baseboard config builds");
        cfg.hvac_sequence_rank = rank;
        cfg.hvac_is_backup = backup;
        let mut eq = EquipmentRegistry::new()
            .create("Electric Baseboard", cfg.clone())
            .expect("the baseboard creates");
        let env = crate::actor::testing::test_env().build();
        eq.init(&cfg, &env).expect("the baseboard initializes");
        eq
    }

    #[test]
    fn two_full_fraction_systems_form_a_group_ordered_by_rank() {
        let a = baseboard("BB-A", 0.6, Some(0));
        let b = baseboard("BB-B", 0.4, Some(1));
        let plan = build(&[a.as_ref(), b.as_ref()], &[]).expect("the plan builds");
        assert_eq!(plan.groups.len(), 1);
        let group = &plan.groups[0];
        assert_eq!(group.members, vec![0, 1]);
        assert_eq!(group.residual_share, 0.0);
        assert_eq!(group.real_load_scale, 1.0);
        assert_eq!(plan.share_in(0, 0), 0.6);
        assert_eq!(plan.share_in(1, 0), 1.0);
    }

    #[test]
    fn a_partial_group_carries_a_residual_and_orders_by_rank() {
        let a = baseboard("BB-A", 0.4, Some(2));
        let b = baseboard("BB-B", 0.2, Some(1));
        let plan = build(&[a.as_ref(), b.as_ref()], &[]).expect("the plan builds");
        let group = &plan.groups[0];
        assert_eq!(
            group.members,
            vec![1, 0],
            "the lower HPXML rank leads the sequence"
        );
        assert!((group.real_load_scale - 0.6).abs() < 1e-12);
        assert_eq!(group.residual_share, 0.4);
        // s_B = round5(0.2 / 0.6) = 0.33333; then R = 0.4 and s_A = 1.0.
        assert_eq!(plan.share_in(1, 0), 0.33333);
        assert_eq!(plan.share_in(0, 0), 1.0);
    }

    #[test]
    fn a_single_full_fraction_system_bypasses_the_plan() {
        let a = baseboard("BB-A", 1.0, Some(0));
        let plan = build(&[a.as_ref()], &[]).expect("the plan builds");
        assert!(
            plan.groups.is_empty(),
            "a single full-fraction system keeps the legacy fast path"
        );
        assert_eq!(plan.group_of(0), None);
        assert_eq!(plan.delivery_scale(0, ThermalCategory::HvacHeating), 1.0);
    }

    #[test]
    fn a_single_partial_system_forms_a_residual_group() {
        let a = baseboard("BB-A", 0.4, Some(0));
        let plan = build(&[a.as_ref()], &[]).expect("the plan builds");
        let group = &plan.groups[0];
        assert_eq!(group.members, vec![0]);
        assert_eq!(group.real_load_scale, 0.4);
        assert_eq!(group.residual_share, 0.6);
        assert_eq!(plan.share_in(0, 0), 1.0);
        assert_eq!(plan.delivery_scale(0, ThermalCategory::HvacHeating), 0.4);
    }

    #[test]
    fn a_separate_backup_is_held_at_a_zero_share() {
        // A full-fraction heat pump plus its full-fraction separate backup:
        // summing both would over-serve, but the backup is a fallback whose
        // fraction does not count. The primary serves the whole load and the
        // backup is held at a zero share so it never runs alongside it.
        let primary = baseboard_with_backup("HP", 1.0, Some(0), false);
        let backup = baseboard_with_backup("Backup", 1.0, Some(1), true);
        let plan = build(&[primary.as_ref(), backup.as_ref()], &[])
            .expect("a heat pump and its separate backup form a valid plan");
        assert_eq!(plan.groups.len(), 1);
        let group = &plan.groups[0];
        assert_eq!(group.members, vec![0, 1]);
        assert_eq!(group.real_load_scale, 1.0);
        assert_eq!(group.residual_share, 0.0);
        assert_eq!(plan.share_in(0, 0), 1.0);
        assert_eq!(plan.share_in(1, 0), 0.0);
    }

    /// A single-zone ideal unit carrying `fraction`, serving both axes.
    fn ideal(name: &str, fraction: f64) -> Box<dyn Equipment> {
        ideal_with_ranks(name, fraction, None, None)
    }

    /// A single-zone ideal unit carrying `fraction` and distinct per-axis ranks.
    fn ideal_with_ranks(
        name: &str,
        fraction: f64,
        heating_rank: Option<u32>,
        cooling_rank: Option<u32>,
    ) -> Box<dyn Equipment> {
        use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
        let mut cfg = EquipmentConfig::from_typed(
            name.to_string(),
            "Ideal HVAC".to_string(),
            hares_equipment::IdealHvacConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(50_000.0),
                cooling_capacity_w: Some(50_000.0),
                fraction_heating_load_served: Some(fraction),
                fraction_cooling_load_served: Some(fraction),
                ideal_capacity_mode: Some(IdealCapacityModeConfig::On),
                ..hares_equipment::IdealHvacConfig::default()
            },
        )
        .expect("the ideal config builds");
        cfg.hvac_sequence_rank = heating_rank;
        cfg.hvac_cooling_sequence_rank = cooling_rank;
        let mut eq = EquipmentRegistry::new()
            .create("Ideal HVAC", cfg.clone())
            .expect("the ideal unit creates");
        let env = crate::actor::testing::test_env().build();
        eq.init(&cfg, &env).expect("the ideal unit initializes");
        eq
    }

    #[test]
    fn a_dual_axis_ideal_unit_uses_its_cooling_rank_on_the_cooling_axis() {
        let mut cooler_cfg = EquipmentConfig::from_typed(
            "Cooler".to_string(),
            "ASHP Cooler".to_string(),
            hares_equipment::HeatPumpCoolerConfig {
                common: hares_equipment::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(5_000.0),
                    cooling_eir: Some(0.3),
                    fraction_cooling_load_served: Some(0.6),
                    ..hares_equipment::HeatPumpCommonConfig::default()
                },
                ..hares_equipment::HeatPumpCoolerConfig::default()
            },
        )
        .expect("the cooler config builds");
        cooler_cfg.hvac_sequence_rank = Some(0);
        let mut cooler = EquipmentRegistry::new()
            .create("ASHP Cooler", cooler_cfg.clone())
            .expect("the cooler creates");
        let env = crate::actor::testing::test_env().build();
        cooler
            .init(&cooler_cfg, &env)
            .expect("the cooler initializes");

        // Ideal HVAC sits earlier in the roster with heating rank 0 and cooling
        // rank 1, alongside a heater at heating rank 1 and the cooler at cooling
        // rank 0. Heating must order [ideal, heater]; cooling must order [cooler, ideal].
        let dual = ideal_with_ranks("Ideal", 0.4, Some(0), Some(1));
        let heater = baseboard("BB", 0.6, Some(1));
        let plan = build(&[dual.as_ref(), cooler.as_ref(), heater.as_ref()], &[])
            .expect("the plan builds");
        assert_eq!(plan.groups.len(), 2);
        assert_eq!(plan.groups[0].axis_category, ThermalCategory::HvacHeating);
        assert_eq!(plan.groups[0].members, vec![0, 2]);
        assert_eq!(plan.groups[1].axis_category, ThermalCategory::HvacCooling);
        assert_eq!(plan.groups[1].members, vec![1, 0]);
        assert_eq!(plan.share_in(1, 1), 0.6);
        assert_eq!(plan.share_in(0, 1), 1.0);
    }

    #[test]
    fn a_partial_ideal_unit_joins_both_axis_groups() {
        // The host heater serves heating only; the ideal unit serves both, so
        // it joins the heating group beside the host and forms the cooling
        // group on its own, with a per-group share.
        let host = baseboard("BB", 0.0, Some(0));
        let dual = ideal("Ideal", 0.4);
        let plan = build(&[host.as_ref(), dual.as_ref()], &[]).expect("the plan builds");
        assert_eq!(plan.groups.len(), 2, "one group per served axis");
        assert_eq!(plan.memberships(0).len(), 1);
        let heating = plan.group_of(1).expect("the ideal unit is planned");
        let memberships = plan.memberships(1);
        assert_eq!(memberships.len(), 2);
        assert_eq!(plan.share_in(1, heating), 1.0);
        let cooling = memberships[1].group;
        assert_eq!(
            plan.groups[cooling].axis_category,
            ThermalCategory::HvacCooling
        );
        assert_eq!(plan.groups[cooling].residual_share, 0.6);
        assert_eq!(plan.share_in(1, cooling), 1.0);
        assert_eq!(plan.groups[heating].residual_share, 0.6);
    }

    #[test]
    fn a_full_fraction_ideal_unit_alone_bypasses_both_axis_groups() {
        let dual = ideal("Ideal", 1.0);
        let plan = build(&[dual.as_ref()], &[]).expect("the plan builds");
        assert!(
            plan.groups.is_empty(),
            "a lone full-fraction both-axis unit keeps the legacy fast path"
        );
        assert!(plan.memberships(0).is_empty());
        assert_eq!(plan.group_of(0), None);
        assert_eq!(plan.delivery_scale(0, ThermalCategory::HvacHeating), 1.0);
    }

    #[test]
    fn rounding_band_aggregate_preserves_the_unclamped_sequence_shares() {
        let a = baseboard("BB-A", 0.33, Some(0));
        let b = baseboard("BB-B", 0.33, Some(1));
        let c = baseboard("BB-C", 0.35, Some(2));
        let plan = build(&[a.as_ref(), b.as_ref(), c.as_ref()], &[])
            .expect("a 1.01 aggregate is accepted as rounding tolerance");

        let group = &plan.groups[0];
        assert_eq!(group.real_load_scale, 1.0);
        assert_eq!(group.residual_share, 0.0);
        assert_eq!(plan.share_in(0, 0), 0.33);
        assert_eq!(
            plan.share_in(1, 0),
            0.49254,
            "the second share is round5(0.33 / 0.67), not a normalized 1.01 split"
        );
        assert_eq!(
            plan.share_in(2, 0),
            1.0,
            "the final member receives the unnormalized remainder, not 0.35 / 1.01"
        );
    }

    /// A single-zone part-fraction heat-pump cooler serving the cooling axis.
    fn cooler(name: &str, fraction: f64) -> Box<dyn Equipment> {
        let cfg = EquipmentConfig::from_typed(
            name.to_string(),
            "ASHP Cooler".to_string(),
            hares_equipment::HeatPumpCoolerConfig {
                common: hares_equipment::HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    cooling_capacity_w: Some(5_000.0),
                    cooling_eir: Some(0.3),
                    fraction_cooling_load_served: Some(fraction),
                    ..hares_equipment::HeatPumpCommonConfig::default()
                },
                ..hares_equipment::HeatPumpCoolerConfig::default()
            },
        )
        .expect("the cooler config builds");
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Cooler", cfg.clone())
            .expect("the cooler creates");
        let env = crate::actor::testing::test_env().build();
        eq.init(&cfg, &env).expect("the cooler initializes");
        eq
    }

    #[test]
    fn cooling_first_zones_reorder_cooling_groups_ahead_of_heating_groups() {
        let heater = baseboard("Heater", 0.6, Some(0));
        let cooler = cooler("Cooler", 0.6);
        let equipment: Vec<&dyn Equipment> = vec![heater.as_ref(), cooler.as_ref()];

        let default_order = build(&equipment, &[]).expect("the default plan builds");
        assert_eq!(default_order.groups.len(), 2);
        assert_eq!(
            default_order.groups[0].axis_category,
            ThermalCategory::HvacHeating
        );
        assert_eq!(
            default_order.groups[1].axis_category,
            ThermalCategory::HvacCooling
        );

        let cooling_first = build(&equipment, &[ZoneId(1)]).expect("the cooling-first plan builds");
        assert_eq!(
            cooling_first.groups[0].axis_category,
            ThermalCategory::HvacCooling
        );
        assert_eq!(
            cooling_first.groups[1].axis_category,
            ThermalCategory::HvacHeating
        );
        assert_eq!(cooling_first.group_of(1), Some(0));
        assert_eq!(cooling_first.group_of(0), Some(1));
        assert_eq!(cooling_first.share_in(1, 0), 1.0);
        assert_eq!(cooling_first.share_in(0, 1), 1.0);
    }

    #[test]
    fn an_over_served_axis_is_rejected() {
        let a = baseboard("BB-A", 1.0, Some(0));
        let b = baseboard("BB-B", 0.5, Some(1));
        let err = build(&[a.as_ref(), b.as_ref()], &[]).expect_err("the aggregate over-serves");
        let message = err.to_string();
        assert!(
            message.contains("aggregate declared load fraction")
                && message.contains("heating")
                && message.contains("BB-A")
                && message.contains("BB-B"),
            "the rejection must name the aggregate, axis, and systems: {message}"
        );
    }

    #[test]
    fn residual_ideal_cooling_condenses_supply_air_at_ten_c() {
        let q_sens = -1_000.0;
        let zone_temp_c = 24.0;
        let zone_humidity_ratio = 0.012;
        let pressure_pa = 101_325.0;

        let (sensible_w, latent_w) =
            residual_ideal_cooling_delivery(q_sens, zone_temp_c, zone_humidity_ratio, pressure_pa);

        let delta_t_c = zone_temp_c - 10.0;
        let cp_moist_j_kg_k =
            (CP_DRY_AIR_KJ_KG_K + zone_humidity_ratio * CP_WATER_VAPOUR_KJ_KG_K) * KJ_TO_J;
        let supply_mass_flow_kg_s = (-q_sens) / (cp_moist_j_kg_k * delta_t_c);
        let w_sat_supply = humidity_ratio_from_tdp(10.0, pressure_pa);
        let expected_latent_w = -supply_mass_flow_kg_s
            * (zone_humidity_ratio - w_sat_supply)
            * LATENT_HEAT_VAPORISATION_0C_J_KG;

        assert!(expected_latent_w < 0.0);
        assert_eq!(sensible_w, q_sens);
        assert!(
            (latent_w - expected_latent_w).abs() <= expected_latent_w.abs() * 1e-12,
            "latent delivery must follow the 10 C supply-air condensation formula: \
             actual={latent_w}, expected={expected_latent_w}"
        );
    }

    #[test]
    fn residual_ideal_cooling_delivers_no_latent_when_supply_is_dry() {
        let q_sens = -800.0;
        let pressure_pa = 101_325.0;
        let w_sat_supply = humidity_ratio_from_tdp(10.0, pressure_pa);
        for humidity_ratio in [-0.001, 0.0, w_sat_supply - 1e-6, w_sat_supply] {
            assert_eq!(
                residual_ideal_cooling_delivery(q_sens, 24.0, humidity_ratio, pressure_pa),
                (q_sens, 0.0),
                "humidity ratio {humidity_ratio} is at or below supply saturation"
            );
        }
        let p_ws = saturation_pressure_pa(10.0);
        for pressure in [p_ws, p_ws * 0.5] {
            assert_eq!(
                residual_ideal_cooling_delivery(q_sens, 24.0, 0.012, pressure),
                (q_sens, 0.0),
                "pressure {pressure} cannot hold supersaturated supply air"
            );
        }
    }

    #[test]
    fn residual_ideal_cooling_suppresses_delivery_without_a_temperature_difference() {
        let q_sens = -1_000.0;
        let pressure_pa = 101_325.0;
        for zone_temp_c in [
            9.0,
            10.0,
            10.0 + RESIDUAL_IDEAL_MIN_DELTA_T_C,
            10.0 + 0.5 * RESIDUAL_IDEAL_MIN_DELTA_T_C,
        ] {
            assert_eq!(
                residual_ideal_cooling_delivery(q_sens, zone_temp_c, 0.012, pressure_pa),
                (0.0, 0.0),
                "zone {zone_temp_c} C has no cooling temperature difference"
            );
        }
        let (sensible_w, latent_w) =
            residual_ideal_cooling_delivery(q_sens, 10.001, 0.012, pressure_pa);
        assert_eq!(sensible_w, q_sens);
        assert!(latent_w < 0.0);
    }

    #[test]
    fn residual_ideal_cooling_fails_closed_on_invalid_inputs() {
        let q_sens = -1_000.0;
        for invalid_q in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                residual_ideal_cooling_delivery(invalid_q, 24.0, 0.012, 101_325.0),
                (0.0, 0.0),
                "a non-finite request {invalid_q} must fail closed"
            );
        }
        for (zone_temp_c, humidity_ratio, pressure_pa) in [
            (f64::NAN, 0.012, 101_325.0),
            (f64::INFINITY, 0.012, 101_325.0),
            (24.0, f64::NAN, 101_325.0),
            (24.0, 0.012, f64::NAN),
            (24.0, 0.012, f64::INFINITY),
            (24.0, 0.012, 0.0),
            (24.0, 0.012, -101_325.0),
        ] {
            assert_eq!(
                residual_ideal_cooling_delivery(q_sens, zone_temp_c, humidity_ratio, pressure_pa),
                (0.0, 0.0),
                "invalid zone state ({zone_temp_c}, {humidity_ratio}, {pressure_pa}) must fail closed"
            );
        }
    }

    #[test]
    fn residual_ideal_heating_and_zero_stay_sensible_only() {
        for q_sens in [0.0, 1_500.0] {
            assert_eq!(
                residual_ideal_cooling_delivery(q_sens, 20.0, 0.012, 101_325.0),
                (q_sens, 0.0)
            );
        }
        assert_eq!(
            residual_ideal_cooling_delivery(500.0, f64::NAN, f64::NAN, f64::NAN),
            (500.0, 0.0),
            "heating must not be gated by cooling-only zone state"
        );
    }

    #[test]
    fn multi_zone_hvac_sharing_a_head_zone_with_another_conditioning_system_fails_closed() {
        let multi = MultiZoneMock::many("MSHP", vec![ZoneId(1), ZoneId(2)], 1.0);
        let baseboard = baseboard("BB-A", 1.0, Some(0));
        let err = build(&[multi.as_ref(), baseboard.as_ref()], &[])
            .expect_err("a shared head zone must fail the roster-freeze guard");
        assert!(matches!(err, HaresError::Dwelling(_)));
        assert!(
            err.to_string().contains(
                "zone 1: multi-zone HVAC 'MSHP' shares a zone with another space-conditioning system"
            ),
            "the failure names the shared zone and system: {err}"
        );
    }

    #[test]
    fn multi_zone_hvac_alone_keeps_identity_sequential_scales() {
        let multi = MultiZoneMock::many("MSHP", vec![ZoneId(1), ZoneId(2)], 1.0);
        let plan = build(&[multi.as_ref()], &[]).expect("an exclusive multi-zone unit builds");
        assert!(
            plan.groups.is_empty(),
            "multi-zone HVAC is excluded from sequential groups"
        );
        let scales = plan.delivery_scales(1);
        assert_eq!(scales[0].heating, 1.0);
        assert_eq!(scales[0].cooling, 1.0);
    }

    #[test]
    fn multi_target_equipment_with_a_non_identity_sequential_scale_fails_closed() {
        let multi = MultiZoneMock::single_multi_target("MSHP", ZoneId(1), 0.5);
        let baseboard = baseboard("BB-A", 0.5, Some(0));
        let err = build(&[multi.as_ref(), baseboard.as_ref()], &[])
            .expect_err("a multi-target unit must not receive a sequential scale");
        assert!(matches!(err, HaresError::Dwelling(_)));
        assert!(
            err.to_string().contains(
                "multi-zone HVAC 'MSHP' received a non-identity sequential delivery scale"
            ),
            "the failure names the non-identity scale: {err}"
        );
    }
}
