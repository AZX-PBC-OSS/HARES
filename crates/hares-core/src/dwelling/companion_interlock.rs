//! Overlap-only crankcase companion interlock planning.
//!
//! A paired air- or mini-split heat pump's heater and cooler share one
//! physical compressor. When the cooler can run below the heater's crankcase
//! activation threshold, the shared compressor's cooling runtime fraction
//! must suppress the heater's crankcase draw. The default ASHP and MSHP
//! lockouts make that impossible (`cooling_min_oat_c >= crankcase_threshold_c`),
//! so pairing is planned only where the thresholds actually overlap.
//!
//! Pairs are matched strictly by the explicit [`Equipment::compressor_pair_id`]
//! identity the resolver or programmatic caller supplied, never by zone,
//! name, rank, or roster adjacency. Duplicate identifiers on one axis fail
//! closed at roster freeze, as does an overlap between an unidentified
//! opposite-axis unit and a unit with no matched counterpart; a matched pair
//! is exempt. The resulting dense maps and the execution-order constraints are
//! rebuilt at every roster freeze; the step path only reads them.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use hares_equipment::Equipment;
use hares_types::{HaresError, ThermalCategory, ZoneId};

use super::Result;
use super::sequential_hvac::SequentialHvacPlan;

/// The roster-frozen overlap-only companion interlock plan.
#[derive(Debug)]
pub(crate) struct CompanionInterlockPlan {
    /// Per equipment index: for a crankcase-active heater with an explicit
    /// overlapping paired cooler, that cooler's index; `None` otherwise.
    pub(crate) cooler_for_heater: Vec<Option<usize>>,
    /// Per equipment index: for a paired overlapping cooler, the heater that
    /// consumes its delivered compressor runtime fraction; `None` otherwise.
    pub(crate) heater_for_cooler: Vec<Option<usize>>,
    /// Zones carrying at least one overlapping pair whose two sides share the
    /// zone. Sequential cooling groups precede heating groups on these zones
    /// so the paired cooler steps before the heater.
    pub(crate) cooling_first_zones: Vec<ZoneId>,
}

impl CompanionInterlockPlan {
    fn empty(equipment_count: usize) -> Self {
        Self {
            cooler_for_heater: vec![None; equipment_count],
            heater_for_cooler: vec![None; equipment_count],
            cooling_first_zones: Vec::new(),
        }
    }
}

struct HeaterUnit<'a> {
    idx: usize,
    pair_id: Option<&'a str>,
    threshold_c: f64,
    axis_active: bool,
}

struct CoolerUnit<'a> {
    idx: usize,
    pair_id: Option<&'a str>,
    min_oat_c: f64,
    axis_active: bool,
}

/// The explicit, non-blank compressor pair identifier of `eq`, if any.
fn explicit_pair_id(eq: &dyn Equipment) -> Option<&str> {
    eq.compressor_pair_id().filter(|id| !id.trim().is_empty())
}

/// Rejects two same-axis units sharing one explicit compressor pair id.
fn reject_duplicate_pair_ids<'a>(
    units: impl Iterator<Item = (usize, Option<&'a str>)>,
    axis: &str,
    equipment: &[&dyn Equipment],
) -> Result<()> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (idx, pair_id) in units {
        let Some(pair_id) = pair_id else {
            continue;
        };
        if let Some(first_idx) = seen.insert(pair_id, idx) {
            return Err(HaresError::Dwelling(format!(
                "duplicate {axis} compressor_pair_id '{pair_id}' on equipment '{}' and '{}': \
                 each {axis} unit must carry a unique compressor_pair_id",
                equipment[first_idx].descriptor().name,
                equipment[idx].descriptor().name,
            )));
        }
    }
    Ok(())
}

/// Plans the companion interlock from the prospective roster.
///
/// # Errors
///
/// `HaresError::Dwelling` when two heaters or two coolers share a non-empty
/// `compressor_pair_id`, or when an overlapping heater/cooler threshold pair
/// has no explicit identifier on at least one side and neither unit is already
/// matched to a counterpart.
pub(crate) fn build(equipment: &[&dyn Equipment]) -> Result<CompanionInterlockPlan> {
    let mut heater_identities = Vec::new();
    let mut heaters = Vec::new();
    let mut coolers = Vec::new();
    for (idx, eq) in equipment.iter().enumerate() {
        let pair_id = explicit_pair_id(*eq);
        let crankcase_threshold_c = eq.crankcase_threshold_c();
        let cooling_min_oat_c = eq.cooling_min_oat_c();
        // HPXML retains zero-fraction equipment specs. Such an axis cannot
        // run, so it must not create an overlap or consume a live partner;
        // its identity still participates in the duplicate checks below.
        let axis_active = eq
            .hvac_load_fraction()
            .is_none_or(|fraction| fraction > 0.0);
        if pair_id.is_some() && (crankcase_threshold_c.is_some() || cooling_min_oat_c.is_none()) {
            // Pair identity belongs to heat-pump heaters and coolers. A
            // cooler always exposes its minimum OAT, so an identified unit
            // without that hook is a heater even when its crankcase heater
            // is disabled and cannot participate in the interlock.
            heater_identities.push((idx, pair_id));
        }
        if let Some(threshold_c) = crankcase_threshold_c {
            heaters.push(HeaterUnit {
                idx,
                pair_id,
                threshold_c,
                axis_active,
            });
        }
        if let Some(min_oat_c) = cooling_min_oat_c {
            coolers.push(CoolerUnit {
                idx,
                pair_id,
                min_oat_c,
                axis_active,
            });
        }
    }

    reject_duplicate_pair_ids(heater_identities.into_iter(), "heater", equipment)?;
    reject_duplicate_pair_ids(
        coolers.iter().map(|c| (c.idx, c.pair_id)),
        "cooler",
        equipment,
    )?;

    let mut plan = CompanionInterlockPlan::empty(equipment.len());
    let cooler_by_pair_id: HashMap<&str, usize> = coolers
        .iter()
        .enumerate()
        .filter(|(_, cooler)| cooler.axis_active)
        .filter_map(|(pos, cooler)| cooler.pair_id.map(|id| (id, pos)))
        .collect();
    let mut heater_matched = vec![false; heaters.len()];
    let mut cooler_matched = vec![false; coolers.len()];

    for (heater_pos, heater) in heaters.iter().enumerate() {
        if !heater.axis_active {
            continue;
        }
        let Some(pair_id) = heater.pair_id else {
            continue;
        };
        let Some(&cooler_pos) = cooler_by_pair_id.get(pair_id) else {
            continue;
        };
        let cooler = &coolers[cooler_pos];
        if cooler.idx == heater.idx {
            continue;
        }
        heater_matched[heater_pos] = true;
        cooler_matched[cooler_pos] = true;
        if cooler.min_oat_c >= heater.threshold_c {
            continue;
        }
        plan.cooler_for_heater[heater.idx] = Some(cooler.idx);
        plan.heater_for_cooler[cooler.idx] = Some(heater.idx);
        let cooler_zone = equipment[cooler.idx].descriptor().zone;
        let heater_zone = equipment[heater.idx].descriptor().zone;
        if let (Some(cooler_zone), Some(heater_zone)) = (cooler_zone, heater_zone)
            && cooler_zone == heater_zone
            && !plan.cooling_first_zones.contains(&cooler_zone)
        {
            plan.cooling_first_zones.push(cooler_zone);
        }
    }

    for (heater_pos, heater) in heaters.iter().enumerate() {
        if heater_matched[heater_pos] || !heater.axis_active {
            continue;
        }
        for (cooler_pos, cooler) in coolers.iter().enumerate() {
            if !cooler.axis_active
                || cooler_matched[cooler_pos]
                || cooler.min_oat_c >= heater.threshold_c
            {
                continue;
            }
            if heater.pair_id.is_some() && cooler.pair_id.is_some() {
                // Two explicit, distinct identifiers: the caller declared
                // separate physical compressors, so no interlock applies.
                continue;
            }
            return Err(HaresError::Dwelling(format!(
                "overlapping heat-pump crankcase and cooling thresholds require explicit \
                 compressor_pair_id on both sides: heater '{}' activates crankcase below {} C \
                 while cooler '{}' cools down to {} C; set matching compressor_pair_id values \
                 if they share a compressor, or distinct compressor_pair_id values if they are \
                 separate physical compressors",
                equipment[heater.idx].descriptor().name,
                heater.threshold_c,
                equipment[cooler.idx].descriptor().name,
                cooler.min_oat_c,
            )));
        }
    }

    Ok(plan)
}

/// Computes the equipment execution order with stage ranks as the primary
/// key. When an overlapping pair exists, cooler-before-heater constraints and
/// cooling-group-before-heating-group constraints on the overlapping zones
/// refine the order while preserving the base order wherever unconstrained.
/// With no overlapping pair the base stable stage order is returned with no
/// change.
pub(crate) fn order_equipment(
    equipment: &[&dyn Equipment],
    interlock: &CompanionInterlockPlan,
    sequential: &SequentialHvacPlan,
) -> Vec<usize> {
    let base = super::compute_equipment_execution_order(equipment);
    if interlock.cooler_for_heater.iter().all(Option::is_none) {
        return base;
    }

    let mut edges: Vec<(usize, usize)> = Vec::new();
    for (heater_idx, cooler_idx) in interlock.cooler_for_heater.iter().enumerate() {
        if let Some(&cooler_idx) = cooler_idx.as_ref() {
            edges.push((cooler_idx, heater_idx));
            // A sequential heating group steps every member as soon as the
            // earliest member in the execution order is reached, so the
            // paired cooler must precede every member of a heating group that
            // contains the paired heater.
            for membership in sequential.memberships(heater_idx) {
                if let Some(group) = sequential.groups.get(membership.group) {
                    for &member in &group.members {
                        if member != cooler_idx {
                            edges.push((cooler_idx, member));
                        }
                    }
                }
            }
        }
    }
    for cooling_group in &sequential.groups {
        if cooling_group.axis_category != ThermalCategory::HvacCooling
            || !interlock.cooling_first_zones.contains(&cooling_group.zone)
        {
            continue;
        }
        for (heating_group_idx, heating_group) in sequential.groups.iter().enumerate() {
            if heating_group.axis_category != ThermalCategory::HvacHeating
                || heating_group.zone != cooling_group.zone
            {
                continue;
            }
            for &cooler_idx in &cooling_group.members {
                // A dual-axis member's own membership order already runs its
                // cooling group first; constraining it against the heating
                // group it also belongs to would create a cycle.
                if sequential
                    .memberships(cooler_idx)
                    .iter()
                    .any(|membership| membership.group == heating_group_idx)
                {
                    continue;
                }
                for &heater_idx in &heating_group.members {
                    if cooler_idx != heater_idx {
                        edges.push((cooler_idx, heater_idx));
                    }
                }
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();

    let count = equipment.len();
    let mut base_position = vec![0usize; count];
    for (position, &idx) in base.iter().enumerate() {
        base_position[idx] = position;
    }
    let mut successors: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut indegree = vec![0usize; count];
    for (from, to) in edges {
        if from == to {
            continue;
        }
        successors[from].push(to);
        indegree[to] += 1;
    }
    let mut ready: BinaryHeap<Reverse<(usize, usize)>> = BinaryHeap::new();
    for &idx in &base {
        if indegree[idx] == 0 {
            ready.push(Reverse((base_position[idx], idx)));
        }
    }
    let mut ordered = Vec::with_capacity(count);
    while let Some(Reverse((_, idx))) = ready.pop() {
        ordered.push(idx);
        for &next in &successors[idx] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.push(Reverse((base_position[next], next)));
            }
        }
    }
    debug_assert_eq!(
        ordered.len(),
        count,
        "companion interlock ordering constraints must be acyclic"
    );
    if ordered.len() == count {
        ordered
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::time::Duration;

    use hares_equipment::EquipmentConfig;
    use hares_types::{
        ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse,
        EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
        PortDeclaration, PortSlots, Telemetry, ThermostatAxes, ZoneId,
    };

    use super::*;
    use crate::dwelling::sequential_hvac::{SequentialHvacPlan, build as build_sequential_plan};

    type Result<T> = std::result::Result<T, HaresError>;

    fn next_id() -> EquipmentId {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x7000);
        EquipmentId(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    struct PairUnit {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        ports: Vec<PortDeclaration>,
        pair_id: Option<String>,
        cooling_min_oat_c: Option<f64>,
        crankcase_threshold_c: Option<f64>,
        axes: Option<ThermostatAxes>,
        load_fraction: Option<f64>,
    }

    impl PairUnit {
        fn heater(name: &str, zone: ZoneId, pair_id: Option<&str>, threshold_c: f64) -> Box<Self> {
            Box::new(Self::new(
                name,
                zone,
                EndUse::HVAC_HEATING,
                pair_id,
                Some(threshold_c),
                None,
                Some(ThermostatAxes::One(hares_types::ThermostatAxis::Heating)),
            ))
        }

        fn cooler(name: &str, zone: ZoneId, pair_id: Option<&str>, min_oat_c: f64) -> Box<Self> {
            Box::new(Self::new(
                name,
                zone,
                EndUse::HVAC_COOLING,
                pair_id,
                None,
                Some(min_oat_c),
                Some(ThermostatAxes::One(hares_types::ThermostatAxis::Cooling)),
            ))
        }

        fn new(
            name: &str,
            zone: ZoneId,
            end_use: EndUse,
            pair_id: Option<&str>,
            crankcase_threshold_c: Option<f64>,
            cooling_min_oat_c: Option<f64>,
            axes: Option<ThermostatAxes>,
        ) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: next_id(),
                    name: name.to_string(),
                    end_use,
                    equipment_type: Cow::Borrowed("PairUnit"),
                    zone: Some(zone),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                ports: Vec::new(),
                pair_id: pair_id.map(str::to_string),
                cooling_min_oat_c,
                crankcase_threshold_c,
                axes,
                load_fraction: Some(1.0),
            }
        }

        fn dual_axis(name: &str, zone: ZoneId, fraction: f64) -> Box<Self> {
            Box::new(Self {
                descriptor: EquipmentDescriptor {
                    id: next_id(),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("PairUnit"),
                    zone: Some(zone),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                ports: Vec::new(),
                pair_id: None,
                cooling_min_oat_c: None,
                crankcase_threshold_c: None,
                axes: Some(ThermostatAxes::Both),
                load_fraction: Some(fraction),
            })
        }

        fn with_load_fraction(mut self: Box<Self>, fraction: f64) -> Box<Self> {
            self.load_fraction = Some(fraction);
            self
        }
    }

    impl Equipment for PairUnit {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> Result<()> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> Result<()> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn load_state(&mut self, _state: &[u8]) -> Result<()> {
            Ok(())
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> Result<()> {
            self.descriptor.id = id;
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> Result<()> {
            Ok(())
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn compressor_pair_id(&self) -> Option<&str> {
            self.pair_id.as_deref()
        }

        fn cooling_min_oat_c(&self) -> Option<f64> {
            self.cooling_min_oat_c
        }

        fn crankcase_threshold_c(&self) -> Option<f64> {
            self.crankcase_threshold_c
        }

        fn thermostat_axes(&self) -> Option<ThermostatAxes> {
            self.axes
        }

        fn hvac_load_fraction(&self) -> Option<f64> {
            self.load_fraction
        }
    }

    fn names(equipment: &[&dyn Equipment]) -> Vec<String> {
        equipment
            .iter()
            .map(|eq| eq.descriptor().name.clone())
            .collect()
    }

    /// Assembled default ASHP and MSHP dwellings keep every dense pairing
    /// entry `None` and their base stage-rank execution order unchanged.
    #[test]
    fn assembled_default_heat_pump_rosters_have_no_interlock_and_unchanged_order() {
        use std::path::PathBuf;

        use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for fixture in ["cz4a_ashp_hpwh", "cz5a_minisplit_gas_wh"] {
            let home = root.join("tests/fixtures/parity").join(fixture);
            let sim_config = SimulationConfig::from_toml(
                "start_time = \"2023-01-25T00:00:00-07:00\"\nduration = 900\ntime_res = 900\nwarmup = \"disabled\"",
            )
            .expect("base sim config");
            let config = crate::DwellingConfig {
                hpxml: InputSource::Path(home.join("building.xml")),
                schedule: Some(InputSource::Path(home.join("schedule.csv"))),
                weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
                defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
                settings: crate::DwellingSettings::new(sim_config, None, 1, None),
                zone_manifest: None,
            };
            let dwelling = crate::Dwelling::from_config(config).expect("the assembly runs");
            assert!(
                dwelling
                    .roster
                    .paired_hp_cooler_for_heater
                    .iter()
                    .all(Option::is_none),
                "{fixture}: the default non-overlapping roster has no interlock entry"
            );
            assert!(
                dwelling
                    .roster
                    .paired_hp_heater_for_cooler
                    .iter()
                    .all(Option::is_none),
                "{fixture}: the reverse map is also inactive"
            );
            let equipment: Vec<&dyn Equipment> =
                dwelling.equipment.iter().map(|eq| eq.as_ref()).collect();
            assert_eq!(
                dwelling.roster.equipment_execution_order,
                crate::dwelling::compute_equipment_execution_order(&equipment),
                "{fixture}: the non-overlapping fast path keeps the base execution order"
            );
        }
    }

    #[test]
    fn non_overlapping_and_missing_id_pairs_leave_no_interlock_and_no_reordering() {
        let zone = ZoneId(1);
        let heater = PairUnit::heater("Heater", zone, Some("pair-a"), 10.0);
        let cooler = PairUnit::cooler("Cooler", zone, Some("pair-a"), 10.0);
        let equipment: Vec<&dyn Equipment> = vec![heater.as_ref(), cooler.as_ref()];
        let plan = build(&equipment).expect("equal thresholds do not overlap");
        assert!(plan.cooler_for_heater.iter().all(Option::is_none));
        assert!(plan.heater_for_cooler.iter().all(Option::is_none));
        assert!(plan.cooling_first_zones.is_empty());
        let sequential = SequentialHvacPlan::default();
        assert_eq!(
            order_equipment(&equipment, &plan, &sequential),
            vec![0, 1],
            "the non-overlapping fast path keeps the base execution order"
        );

        let default_heater = PairUnit::heater("Default Heater", zone, None, 10.0);
        let default_cooler = PairUnit::cooler("Default Cooler", zone, None, 10.0);
        let default_equipment: Vec<&dyn Equipment> =
            vec![default_heater.as_ref(), default_cooler.as_ref()];
        let default_plan = build(&default_equipment).expect("default thresholds do not overlap");
        assert!(default_plan.cooler_for_heater.iter().all(Option::is_none));
        assert!(default_plan.cooling_first_zones.is_empty());
        assert_eq!(
            order_equipment(&default_equipment, &default_plan, &sequential),
            vec![0, 1]
        );
    }

    #[test]
    fn overlapping_explicit_pair_records_both_directions_and_orders_cooler_first() {
        let zone = ZoneId(1);
        let heater = PairUnit::heater("Heater", zone, Some("pair-a"), 10.0);
        let cooler = PairUnit::cooler("Cooler", zone, Some("pair-a"), 0.0);
        let equipment: Vec<&dyn Equipment> = vec![heater.as_ref(), cooler.as_ref()];
        let plan = build(&equipment).expect("an explicit pair is accepted");
        assert_eq!(plan.cooler_for_heater, vec![Some(1), None]);
        assert_eq!(plan.heater_for_cooler, vec![None, Some(0)]);
        assert_eq!(plan.cooling_first_zones, vec![zone]);
        let sequential = SequentialHvacPlan::default();
        assert_eq!(
            order_equipment(&equipment, &plan, &sequential),
            vec![1, 0],
            "the paired cooler precedes its heater"
        );
    }

    #[test]
    fn matched_pair_alongside_a_single_mode_heat_pump_is_accepted() {
        let zone = ZoneId(1);
        let paired_heater = PairUnit::heater("Paired Heater", zone, Some("pair-a"), 10.0);
        let paired_cooler = PairUnit::cooler("Paired Cooler", zone, Some("pair-a"), 0.0);
        let heating_only = PairUnit::heater("Heating Only", zone, None, 10.0);
        let equipment: Vec<&dyn Equipment> = vec![
            paired_heater.as_ref(),
            paired_cooler.as_ref(),
            heating_only.as_ref(),
        ];
        let plan = build(&equipment)
            .expect("a matched pair beside a single-mode heat pump must not false-trigger");
        assert_eq!(plan.cooler_for_heater, vec![Some(1), None, None]);
        assert_eq!(plan.heater_for_cooler, vec![None, Some(0), None]);

        let cooling_only = PairUnit::cooler("Cooling Only", zone, None, 0.0);
        let equipment: Vec<&dyn Equipment> = vec![
            paired_heater.as_ref(),
            paired_cooler.as_ref(),
            cooling_only.as_ref(),
        ];
        let plan = build(&equipment)
            .expect("a matched pair beside a single-mode cooler must not false-trigger");
        assert_eq!(plan.cooler_for_heater, vec![Some(1), None, None]);
        assert_eq!(plan.heater_for_cooler, vec![None, Some(0), None]);
    }

    #[test]
    fn unidentified_overlapping_pairs_fail_closed_but_distinct_ids_stay_separate() {
        let zone = ZoneId(1);
        for (heater_id, cooler_id) in [
            (None, None),
            (None, Some("cooler-b")),
            (Some("heater-a"), None),
        ] {
            let heater = PairUnit::heater("Heater", zone, heater_id, 10.0);
            let cooler = PairUnit::cooler("Cooler", zone, cooler_id, 0.0);
            let equipment: Vec<&dyn Equipment> = vec![heater.as_ref(), cooler.as_ref()];
            let err = build(&equipment).expect_err("missing ids on an overlap must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("compressor_pair_id")
                    && message.contains("Heater")
                    && message.contains("Cooler"),
                "the error must name the missing identity and both units: {message}"
            );
        }

        let heater = PairUnit::heater("Heater", zone, Some("heater-a"), 10.0);
        let cooler = PairUnit::cooler("Cooler", zone, Some("cooler-b"), 0.0);
        let equipment: Vec<&dyn Equipment> = vec![heater.as_ref(), cooler.as_ref()];
        let plan = build(&equipment).expect("distinct ids declare separate compressors");
        assert!(plan.cooler_for_heater.iter().all(Option::is_none));
        assert!(plan.heater_for_cooler.iter().all(Option::is_none));
        assert!(plan.cooling_first_zones.is_empty());
    }

    #[test]
    fn duplicate_pair_ids_on_either_axis_fail_closed_naming_the_duplicate() {
        let zone = ZoneId(1);
        let heater_a = PairUnit::heater("Heater A", zone, Some("dup-heater"), 10.0);
        let heater_b = PairUnit::heater("Heater B", zone, Some("dup-heater"), 10.0);
        let equipment: Vec<&dyn Equipment> = vec![heater_a.as_ref(), heater_b.as_ref()];
        let err = build(&equipment).expect_err("two heaters may not share one pair id");
        let message = err.to_string();
        assert!(
            message.contains("dup-heater")
                && message.contains("heater")
                && message.contains("Heater A")
                && message.contains("Heater B"),
            "the duplicate error must name the id, axis, and both units: {message}"
        );

        let cooler_a = PairUnit::cooler("Cooler A", zone, Some("dup-cooler"), 0.0);
        let cooler_b = PairUnit::cooler("Cooler B", zone, Some("dup-cooler"), 0.0);
        let equipment: Vec<&dyn Equipment> = vec![cooler_a.as_ref(), cooler_b.as_ref()];
        let err = build(&equipment).expect_err("two coolers may not share one pair id");
        let message = err.to_string();
        assert!(
            message.contains("dup-cooler")
                && message.contains("cooler")
                && message.contains("Cooler A")
                && message.contains("Cooler B"),
            "the duplicate error must name the id, axis, and both units: {message}"
        );

        let mut inactive_a = PairUnit::heater("Inactive A", zone, Some("dup-inactive"), 10.0);
        inactive_a.crankcase_threshold_c = None;
        let mut inactive_b = PairUnit::heater("Inactive B", zone, Some("dup-inactive"), 10.0);
        inactive_b.crankcase_threshold_c = None;
        let equipment: Vec<&dyn Equipment> = vec![inactive_a.as_ref(), inactive_b.as_ref()];
        let err = build(&equipment)
            .expect_err("duplicate heater identities remain invalid with crankcase draw disabled");
        let message = err.to_string();
        assert!(
            message.contains("dup-inactive")
                && message.contains("heater")
                && message.contains("Inactive A")
                && message.contains("Inactive B"),
            "disabled crankcase draw must not hide a duplicate heater identity: {message}"
        );
    }

    #[test]
    fn half_pairs_and_single_mode_units_are_accepted_without_an_interlock() {
        let zone = ZoneId(1);
        let lone_heater = PairUnit::heater("Lone Heater", zone, Some("half-a"), 10.0);
        let lone_cooler = PairUnit::cooler("Lone Cooler", zone, Some("half-b"), 0.0);
        let equipment: Vec<&dyn Equipment> = vec![lone_heater.as_ref(), lone_cooler.as_ref()];
        let plan = build(&equipment).expect("explicit distinct half-pairs stay separate");
        assert!(plan.cooler_for_heater.iter().all(Option::is_none));
        assert!(plan.heater_for_cooler.iter().all(Option::is_none));
        assert!(plan.cooling_first_zones.is_empty());

        let heating_only = PairUnit::heater("Heating Only", zone, None, 10.0);
        let equipment: Vec<&dyn Equipment> = vec![heating_only.as_ref()];
        assert!(
            build(&equipment)
                .expect("a lone unidentified heater has no overlapping cooler")
                .cooler_for_heater
                .iter()
                .all(Option::is_none)
        );

        let cooling_only = PairUnit::cooler("Cooling Only", zone, None, 0.0);
        let equipment: Vec<&dyn Equipment> = vec![cooling_only.as_ref()];
        assert!(
            build(&equipment)
                .expect("a lone unidentified cooler has no overlapping heater")
                .heater_for_cooler
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn two_pairs_in_one_zone_link_independently_without_cross_wiring() {
        let zone = ZoneId(1);
        let heater_a = PairUnit::heater("Heater A", zone, Some("pair-a"), 10.0);
        let heater_b = PairUnit::heater("Heater B", zone, Some("pair-b"), 10.0);
        let cooler_b = PairUnit::cooler("Cooler B", zone, Some("pair-b"), 0.0);
        let cooler_a = PairUnit::cooler("Cooler A", zone, Some("pair-a"), 0.0);
        let equipment: Vec<&dyn Equipment> = vec![
            heater_a.as_ref(),
            heater_b.as_ref(),
            cooler_b.as_ref(),
            cooler_a.as_ref(),
        ];
        let plan = build(&equipment).expect("two explicit pairs are accepted");
        assert_eq!(plan.cooler_for_heater, vec![Some(3), Some(2), None, None]);
        assert_eq!(plan.heater_for_cooler, vec![None, None, Some(1), Some(0)]);
        assert_eq!(
            names(&equipment),
            ["Heater A", "Heater B", "Cooler B", "Cooler A"]
        );
    }

    #[test]
    fn dual_axis_unit_with_overlapping_pair_remaps_memberships_and_orders_acyclically() {
        let zone = ZoneId(1);
        let heater =
            PairUnit::heater("Paired Heater", zone, Some("pair-a"), 10.0).with_load_fraction(0.6);
        let cooler =
            PairUnit::cooler("Paired Cooler", zone, Some("pair-a"), 0.0).with_load_fraction(0.6);
        let dual = PairUnit::dual_axis("Ideal Fallback", zone, 0.4);
        let equipment: Vec<&dyn Equipment> = vec![dual.as_ref(), heater.as_ref(), cooler.as_ref()];

        let interlock = build(&equipment).expect("the explicit overlapping pair builds");
        assert_eq!(interlock.cooling_first_zones, vec![zone]);
        let sequential = build_sequential_plan(&equipment, &interlock.cooling_first_zones)
            .expect("the sequential plan builds");
        assert_eq!(sequential.groups.len(), 2);
        assert_eq!(
            sequential.groups[0].axis_category,
            ThermalCategory::HvacCooling,
            "the cooling group precedes the heating group on the overlap zone"
        );
        assert_eq!(
            sequential.groups[1].axis_category,
            ThermalCategory::HvacHeating
        );
        let memberships = sequential.memberships(0);
        assert_eq!(memberships.len(), 2);
        assert_eq!(
            memberships[0].group, 0,
            "the dual-axis unit lists its cooling membership before its heating membership"
        );
        assert_eq!(memberships[1].group, 1);

        let order = order_equipment(&equipment, &interlock, &sequential);
        let mut permutation = order.clone();
        permutation.sort_unstable();
        assert_eq!(
            permutation,
            vec![0, 1, 2],
            "the execution order is a complete permutation"
        );
        let position = |idx: usize| order.iter().position(|&entry| entry == idx).unwrap();
        assert!(
            position(2) < position(1),
            "the paired cooler (2) must precede the paired heater (1): {order:?}"
        );
        assert!(
            position(2) < position(0),
            "the paired cooler (2) must precede the dual-axis heating member (0): {order:?}"
        );
    }
}
