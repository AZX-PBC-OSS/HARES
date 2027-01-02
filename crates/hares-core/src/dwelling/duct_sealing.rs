//! Live duct-sealing updates and the resolved duct-distribution read-back.
//!
//! A duct-sealing update mutates one unit's live duct distribution or,
//! through [`Dwelling::seal_all_ducts`], every ducted HVAC unit atomically.
//! Both paths prepare every target read-only before any mutation, capture
//! rollback backups for the effective targets, apply the update, and extend
//! the dwelling's port-slot layout monotonically when the new distribution
//! declares additional thermal or humidity zones.

use std::collections::{HashMap, HashSet};

use hares_equipment::{ComponentRollback, EquipmentRollback};
use hares_types::{
    DuctSealingUpdate, FluidType, HaresError, LoopId, PortDeclaration, PortSlotExtension,
    ReplayBlocker, ResolvedDuctDistribution, ZoneId,
};

use super::Dwelling;

type Result<T> = std::result::Result<T, HaresError>;

/// One effective duct-sealing target with its pre-apply rollback backup.
struct PreparedDuctTarget {
    position: usize,
    backup: EquipmentRollback,
}

impl Dwelling {
    /// The full resolved duct distribution of the equipment named `name`.
    ///
    /// Returns `Ok(None)` when the named equipment exists but is not an HVAC
    /// unit with a duct distribution. Unknown names fail with
    /// [`HaresError::Equipment`].
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when no equipment has the name.
    pub fn duct_distribution(&self, name: &str) -> Result<Option<ResolvedDuctDistribution>> {
        let position = self.equipment_position(name)?;
        Ok(self.equipment[position].duct_distribution())
    }

    /// Applies a live duct-sealing update to the ducted HVAC unit named
    /// `name`, returning the unit's effective distribution system efficiency
    /// after the update.
    ///
    /// The update is validated and resolved in full before anything mutates.
    /// A valid update that already matches the unit's current distribution is
    /// a no-op: it returns the current effective DSE and records no replay
    /// blocker. An effective change updates the unit's live duct
    /// configuration and distribution, extends the dwelling's port-slot
    /// layout monotonically when new thermal or humidity zones are declared,
    /// refreshes the resolved metadata, and records
    /// [`ReplayBlocker::EquipmentChanged`].
    ///
    /// The returned scalar is the unit's
    /// [`hvac`](hares_types::ResolvedDuctDistribution::effective_duct_dse)
    /// read verbatim: the static split's `served_fraction` for direct-DSE and
    /// static ASHRAE 152 units, `1.0` for a live coupled dynamic-duct unit,
    /// and the legacy effective DSE for a legacy unit.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when the update is empty or out of range,
    /// when the named equipment is unknown or is not a ducted HVAC unit, or
    /// when the pre-apply rollback snapshot cannot be captured;
    /// [`HaresError::Physics`] when a candidate ASHRAE 152 resolution cannot
    /// be represented;
    /// [`HaresError::DwellingCorrupted`] if an unexpected apply failure could
    /// not be rolled back cleanly.
    pub fn update_duct_sealing(&mut self, name: &str, update: DuctSealingUpdate) -> Result<f64> {
        update.validate()?;
        let position = self.equipment_position(name)?;
        let changed = self.plan_duct_sealing_targets(&[position], update)?;
        if changed.is_empty() {
            let distribution = self.equipment[position]
                .duct_distribution()
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "{}: this equipment has no duct distribution to update",
                        self.equipment[position].descriptor().name
                    ))
                })?;
            return Ok(distribution.effective_duct_dse);
        }
        self.apply_duct_sealing_targets(update, &changed)?;
        Ok(self.equipment[position]
            .duct_distribution()
            .expect("a duct-sealing target always reports its distribution")
            .effective_duct_dse)
    }

    /// Applies a duct-sealing update to every ducted HVAC unit in the
    /// dwelling atomically, returning how many units changed.
    ///
    /// Every target is prepared read-only before any unit mutates, so a
    /// rejection on any one target leaves every unit, the port-slot layout,
    /// the resolved model, and the replay blockers untouched. Valid no-op
    /// targets are filtered out before mutation, so an update that changes
    /// nothing returns `Ok(0)` and records no replay blocker. An effective
    /// change refreshes every changed unit's resolved metadata, extends the
    /// port-slot layout monotonically, and records
    /// [`ReplayBlocker::EquipmentChanged`] once.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when the update is empty or out of range or
    /// when a pre-apply rollback snapshot cannot be captured;
    /// [`HaresError::Physics`] when any ducted target's candidate ASHRAE 152
    /// resolution cannot be represented;
    /// [`HaresError::DwellingCorrupted`] if an unexpected apply failure could
    /// not be rolled back cleanly.
    pub fn seal_all_ducts(&mut self, update: DuctSealingUpdate) -> Result<usize> {
        update.validate()?;
        let positions: Vec<usize> = self
            .equipment
            .iter()
            .enumerate()
            .filter_map(|(position, eq)| eq.supports_duct_sealing().then_some(position))
            .collect();
        let changed = self.plan_duct_sealing_targets(&positions, update)?;
        if changed.is_empty() {
            return Ok(0);
        }
        self.apply_duct_sealing_targets(update, &changed)
    }

    /// Phase 1 of the shared two-phase duct-sealing path: prepares every
    /// target read-only and returns the effective targets with their
    /// candidate distributions. Any validation or preparation failure leaves
    /// every target and the dwelling untouched.
    fn plan_duct_sealing_targets(
        &self,
        positions: &[usize],
        update: DuctSealingUpdate,
    ) -> Result<Vec<(usize, ResolvedDuctDistribution)>> {
        let mut changed = Vec::new();
        for &position in positions {
            let eq = self.equipment[position].as_ref();
            let name = eq.descriptor().name.as_str();
            let candidate = eq
                .prepare_duct_sealing_update(update)
                .map_err(|err| with_equipment_context(err, name))?;
            let current = eq.duct_distribution().ok_or_else(|| {
                HaresError::Equipment(format!(
                    "{name}: this equipment has no duct distribution to update"
                ))
            })?;
            if candidate != current {
                changed.push((position, candidate));
            }
        }
        Ok(changed)
    }

    /// Phase 2 of the shared two-phase duct-sealing path: captures rollback
    /// backups for every effective target, applies the update, extends the
    /// port-slot layout monotonically, refreshes resolved metadata, and
    /// records the replay blocker once.
    fn apply_duct_sealing_targets(
        &mut self,
        update: DuctSealingUpdate,
        changed: &[(usize, ResolvedDuctDistribution)],
    ) -> Result<usize> {
        let mut prepared = Vec::with_capacity(changed.len());
        for &(position, _) in changed {
            let backup = self.equipment[position].save_rollback_state()?;
            prepared.push(PreparedDuctTarget { position, backup });
        }

        let mut applied: Vec<usize> = Vec::with_capacity(prepared.len());
        for (idx, target) in prepared.iter().enumerate() {
            let name = self.equipment[target.position].descriptor().name.clone();
            match self.equipment[target.position].apply_duct_sealing(update) {
                Ok(true) => applied.push(idx),
                Ok(false) => {}
                Err(err) => {
                    let err = with_equipment_context(err, &name);
                    let failures = self.rollback_duct_targets(&prepared, &applied, Some(idx));
                    if failures.is_empty() {
                        return Err(err);
                    }
                    return Err(self.latch_corrupted(format!(
                        "duct sealing update failed ({err}) and rollback also failed ({})",
                        failures.join("; ")
                    )));
                }
            }
        }
        if applied.is_empty() {
            return Ok(0);
        }

        let extension = match self.plan_ports_from_live_equipment() {
            Ok((extension, merged_loop_types)) => (extension, merged_loop_types),
            Err(err) => {
                let failures = self.rollback_duct_targets(&prepared, &applied, None);
                if failures.is_empty() {
                    return Err(err);
                }
                return Err(self.latch_corrupted(format!(
                    "duct sealing port extension failed ({err}) and rollback also failed ({})",
                    failures.join("; ")
                )));
            }
        };
        self.extend_ports_from_live_equipment(&extension.0, extension.1);

        debug_assert_eq!(
            self.resolved.equipment.len(),
            self.equipment.len(),
            "resolved equipment list is aligned with the live roster"
        );
        for &idx in &applied {
            let position = prepared[idx].position;
            let live =
                crate::resolved::ResolvedEquipmentLive::capture(self.equipment[position].as_ref());
            live.apply(&mut self.resolved.equipment[position]);
        }
        self.record_replay_blocker(ReplayBlocker::EquipmentChanged);
        Ok(applied.len())
    }

    /// Restores the failing target (if it was reached) and every previously
    /// applied target from its pre-apply backup. Returns one description per
    /// target whose rollback did not report a clean restore.
    fn rollback_duct_targets(
        &mut self,
        prepared: &[PreparedDuctTarget],
        applied: &[usize],
        failed: Option<usize>,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        if let Some(idx) = failed {
            self.rollback_duct_target(&prepared[idx], &mut failures);
        }
        for &idx in applied.iter().rev() {
            self.rollback_duct_target(&prepared[idx], &mut failures);
        }
        failures
    }

    fn rollback_duct_target(&mut self, target: &PreparedDuctTarget, failures: &mut Vec<String>) {
        let position = target.position;
        let name = self.equipment[position].descriptor().name.clone();
        match self.equipment[position].rollback_state(&target.backup) {
            ComponentRollback::Restored | ComponentRollback::RestoredWithHookError(_) => {}
            ComponentRollback::Corrupted(err) => {
                failures.push(format!("'{name}': {err}"));
            }
        }
    }

    /// Plans the append-only port-slot extension declared by the live
    /// equipment roster without mutating any live buffer.
    pub(super) fn plan_ports_from_live_equipment(
        &self,
    ) -> Result<(PortSlotExtension, HashMap<LoopId, FluidType>)> {
        let declarations: Vec<PortDeclaration> = self
            .equipment
            .iter()
            .flat_map(|eq| eq.ports())
            .copied()
            .collect();
        let env_zone_ids: HashSet<ZoneId> =
            self.latest_env.zones.iter().map(|zone| zone.id).collect();
        let mut staged_ports = self.ports.clone();
        let extension = staged_ports.extend_from_declarations(
            &declarations,
            &env_zone_ids,
            self.fluid_solver.loop_types(),
        )?;
        let merged_loop_types = extension.merged_loop_types(self.fluid_solver.loop_types());
        Ok((extension, merged_loop_types))
    }

    /// Applies a planned live port extension identically to `ports`,
    /// `rollback_ports`, and the observe build's `port_snapshot_buf`, and
    /// merges any new fluid loop types into the live solver map.
    ///
    /// Refreshes the per-equipment step scopes unconditionally: a duct-sealing
    /// update can add thermal or humidity declarations to an existing unit for
    /// zones whose slots already existed in `ports`, leaving `extension`
    /// empty while the unit's `ports()` changed.
    pub(super) fn extend_ports_from_live_equipment(
        &mut self,
        extension: &PortSlotExtension,
        merged_loop_types: HashMap<LoopId, FluidType>,
    ) {
        if !extension.is_empty() {
            extension.apply_to(&mut self.ports);
            extension.apply_to(&mut self.rollback_ports);
            #[cfg(feature = "observe")]
            extension.apply_to(&mut self.port_snapshot_buf);
            self.fluid_solver.install_loop_types(merged_loop_types);
        }
        self.refresh_equipment_step_caches();
    }
}

/// Prefixes a target's equipment name onto an error that does not carry it,
/// keeping the error category so multi-target failures name their source.
fn with_equipment_context(err: HaresError, name: &str) -> HaresError {
    match err {
        HaresError::Equipment(message) if !message.starts_with(name) => {
            HaresError::Equipment(format!("{name}: {message}"))
        }
        HaresError::Physics(message) => HaresError::Physics(format!("{name}: {message}")),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::time::Duration;

    use hares_envelope::{FluidSolver, FluidSolverConfig};
    use hares_equipment::{ComponentRollback, Equipment, EquipmentConfig, EquipmentRollback};
    use hares_types::{
        ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, DuctDistributionMode,
        DuctSealingUpdate, EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId,
        ExecutionStage, FluidNode, FluidNodeId, FluidNodeRole, FluidType, FuelType, HaresError,
        LoopId, LoopTopology, OperatingMode, PortContribution, PortDeclaration, PortSlots,
        ReplayBlocker, ResolvedDuctDistribution, SplitterBranch, SplitterNode, Telemetry,
        ThermalCategory, ZoneId,
    };
    use serde::{Deserialize, Serialize};

    use super::super::Dwelling;

    type Result<T> = std::result::Result<T, HaresError>;

    #[derive(Clone, Copy)]
    enum StubRollback {
        Restored,
        RestoredWithHookError,
        Corrupted,
    }

    #[derive(Serialize, Deserialize)]
    struct DuctStubState {
        dse: Option<f64>,
        ports_active: bool,
    }

    struct DuctStub {
        descriptor: EquipmentDescriptor,
        ports: Vec<PortDeclaration>,
        telemetry: Telemetry,
        core_output: CoreOutput,
        initialized: bool,
        distribution: Option<ResolvedDuctDistribution>,
        activate_ports_zone: Option<ZoneId>,
        fail_preparation: bool,
        fail_apply_after_mutation: bool,
        rollback: StubRollback,
        declared_only: bool,
        step_write_zone: Option<ZoneId>,
        step_thermal_w: f64,
        step_humidity_kg_s: f64,
        fail_after_step_write: bool,
    }

    impl DuctStub {
        fn ducted(name: &str, dse: f64) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("DuctStub"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                ports: Vec::new(),
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                initialized: false,
                distribution: Some(ResolvedDuctDistribution {
                    mode: DuctDistributionMode::Static,
                    effective_duct_dse: dse,
                    served_fraction: dse,
                    duct_loss_fraction: 0.0,
                    supply_leakage_frac: 0.0,
                    return_leakage_frac: 0.0,
                    supply_r_m2_k_w: 0.0,
                    return_r_m2_k_w: 0.0,
                    supply_ua_w_k: 0.0,
                    return_ua_w_k: 0.0,
                    fallback_served_fraction: None,
                }),
                activate_ports_zone: None,
                fail_preparation: false,
                fail_apply_after_mutation: false,
                rollback: StubRollback::Restored,
                declared_only: false,
                step_write_zone: None,
                step_thermal_w: 0.0,
                step_humidity_kg_s: 0.0,
                fail_after_step_write: false,
            }
        }

        fn declared_only(mut self) -> Self {
            self.declared_only = true;
            self
        }

        fn writing_and_failing(mut self, zone: ZoneId, thermal_w: f64, humidity_kg_s: f64) -> Self {
            self.step_write_zone = Some(zone);
            self.step_thermal_w = thermal_w;
            self.step_humidity_kg_s = humidity_kg_s;
            self.fail_after_step_write = true;
            self
        }

        fn non_ducted(name: &str) -> Self {
            let mut stub = Self::ducted(name, 1.0);
            stub.distribution = None;
            stub
        }

        fn candidate(&self, update: DuctSealingUpdate) -> Result<ResolvedDuctDistribution> {
            update
                .validate()
                .map_err(|err| HaresError::Equipment(err.to_string()))?;
            if self.fail_preparation {
                return Err(HaresError::Equipment(
                    "injected preparation failure".to_string(),
                ));
            }
            let current = self.distribution.ok_or_else(|| {
                HaresError::Equipment(format!(
                    "{}: this equipment has no duct distribution to update",
                    self.descriptor.name
                ))
            })?;
            let dse = update.dse.unwrap_or(current.served_fraction);
            Ok(ResolvedDuctDistribution {
                effective_duct_dse: dse,
                served_fraction: dse,
                ..current
            })
        }
    }

    impl Equipment for DuctStub {
        fn writes_only_declared_ports(&self) -> bool {
            self.declared_only
        }

        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(&mut self, _config: &EquipmentConfig, _env: &EnvironmentState) -> Result<()> {
            Ok(())
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> Result<()> {
            hares_equipment::apply_identity_write(self.initialized, &mut self.descriptor, id)
                .map_err(|err| HaresError::Equipment(err.to_string()))
        }

        fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> Result<()> {
            if let Some(zone) = self.step_write_zone
                && self.ports.iter().any(|decl| {
                    decl.port_type == hares_types::PortType::Thermal && decl.zone == Some(zone)
                })
            {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: self.step_thermal_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    category: ThermalCategory::InternalGain,
                })?;
                if self.step_humidity_kg_s != 0.0 {
                    ports.accumulate(&PortContribution::Humidity {
                        zone,
                        moisture_mass_flow_kg_s: self.step_humidity_kg_s,
                        paired_latent_gain_w: 0.0,
                    })?;
                }
                if self.fail_after_step_write {
                    return Err(HaresError::Equipment("injected step failure".to_string()));
                }
            }
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> Result<Vec<u8>> {
            serde_json::to_vec(&DuctStubState {
                dse: self
                    .distribution
                    .map(|distribution| distribution.effective_duct_dse),
                ports_active: !self.ports.is_empty(),
            })
            .map_err(|err| HaresError::Equipment(format!("stub save failed: {err}")))
        }

        fn load_state(&mut self, state: &[u8]) -> Result<()> {
            let decoded: DuctStubState = serde_json::from_slice(state)
                .map_err(|err| HaresError::Equipment(format!("stub load failed: {err}")))?;
            if let (Some(dse), Some(distribution)) = (decoded.dse, self.distribution.as_mut()) {
                distribution.effective_duct_dse = dse;
                distribution.served_fraction = dse;
            }
            if decoded.ports_active {
                if let Some(zone) = self.activate_ports_zone {
                    self.ports = vec![
                        PortDeclaration::thermal(zone),
                        PortDeclaration::humidity(zone),
                    ];
                }
            } else {
                self.ports.clear();
            }
            Ok(())
        }

        fn rollback_state(&mut self, state: &EquipmentRollback) -> ComponentRollback {
            let bytes = state.as_bytes().expect("stub backups use raw bytes");
            match self.rollback {
                StubRollback::Restored => match self.load_state(bytes) {
                    Ok(()) => ComponentRollback::Restored,
                    Err(err) => ComponentRollback::Corrupted(err),
                },
                StubRollback::RestoredWithHookError => {
                    self.load_state(bytes).expect("the stub backup restores");
                    ComponentRollback::RestoredWithHookError(HaresError::Control(
                        "injected rollback hook error".to_string(),
                    ))
                }
                StubRollback::Corrupted => ComponentRollback::Corrupted(HaresError::Equipment(
                    "injected rollback failure".to_string(),
                )),
            }
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> Result<()> {
            Ok(())
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn is_initialized(&self) -> bool {
            self.initialized
        }

        fn mark_initialized(&mut self) {
            self.initialized = true;
        }

        fn unmark_initialized(&mut self) {
            self.initialized = false;
        }

        fn supports_duct_sealing(&self) -> bool {
            self.distribution.is_some()
        }

        fn duct_distribution(&self) -> Option<ResolvedDuctDistribution> {
            self.distribution
        }

        fn prepare_duct_sealing_update(
            &self,
            update: DuctSealingUpdate,
        ) -> Result<ResolvedDuctDistribution> {
            self.candidate(update)
        }

        fn apply_duct_sealing(&mut self, update: DuctSealingUpdate) -> Result<bool> {
            let candidate = self.candidate(update)?;
            match self.distribution.as_mut() {
                Some(distribution) if *distribution != candidate => {
                    *distribution = candidate;
                    if let Some(zone) = self.activate_ports_zone {
                        self.ports = vec![
                            PortDeclaration::thermal(zone),
                            PortDeclaration::humidity(zone),
                        ];
                    }
                    if self.fail_apply_after_mutation {
                        return Err(HaresError::Equipment("injected apply failure".to_string()));
                    }
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
    }

    fn minimal_dwelling() -> Dwelling {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("dwelling.toml");
        std::fs::write(
            &path,
            r#"building_id = 1

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 1200
output_chunk_size = 100
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#,
        )
        .expect("the minimal TOML writes");
        Dwelling::from_toml_config(&path).expect("the minimal dwelling builds")
    }

    fn add(dwelling: &mut Dwelling, stub: DuctStub) {
        dwelling
            .add_equipment(Box::new(stub))
            .expect("the stub joins the roster");
    }

    fn install_splitter_loop(dwelling: &mut Dwelling) {
        let loop_id = LoopId(1);
        let topology = LoopTopology::new(
            loop_id,
            vec![
                FluidNode::new(FluidNodeId(0), FluidNodeRole::Source),
                FluidNode::new(FluidNodeId(1), FluidNodeRole::Splitter),
                FluidNode::new(FluidNodeId(2), FluidNodeRole::Sink),
            ],
            vec![
                (FluidNodeId(0), FluidNodeId(1)),
                (FluidNodeId(1), FluidNodeId(2)),
            ],
        )
        .with_splitters(vec![SplitterNode {
            node_id: FluidNodeId(1),
            inlet_node_id: FluidNodeId(0),
            branches: vec![SplitterBranch {
                node_id: FluidNodeId(2),
                requested_flow_kg_s: 0.0,
                resistance_coefficient: 1.0,
            }],
        }]);
        let config = FluidSolverConfig {
            loop_topologies: HashMap::from([(loop_id, topology)]),
            ..FluidSolverConfig::default()
        };
        dwelling.fluid_solver = FluidSolver::new(config, &[(loop_id, FluidType::Water)])
            .expect("the splitter-loop fluid solver builds");
    }

    fn blocker_count(dwelling: &Dwelling, blocker: ReplayBlocker) -> usize {
        dwelling
            .replay_blockers
            .iter()
            .filter(|entry| **entry == blocker)
            .count()
    }

    fn snapshot(dwelling: &Dwelling) -> Vec<Option<ResolvedDuctDistribution>> {
        dwelling
            .equipment
            .iter()
            .map(|eq| eq.duct_distribution())
            .collect()
    }

    #[test]
    fn duct_update_rejects_invalid_and_non_ducted_targets_without_mutation() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("Ducted", 0.9));
        add(&mut dwelling, DuctStub::non_ducted("Ductless"));
        add(&mut dwelling, DuctStub::non_ducted("Load"));
        dwelling.replay_blockers.clear();
        let before = snapshot(&dwelling);

        for update in [
            DuctSealingUpdate::default(),
            DuctSealingUpdate {
                dse: Some(0.0),
                ..DuctSealingUpdate::default()
            },
            DuctSealingUpdate {
                supply_leakage_frac: Some(1.0),
                ..DuctSealingUpdate::default()
            },
        ] {
            let err = dwelling
                .update_duct_sealing("Ducted", update)
                .expect_err("invalid update fails closed");
            assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
            assert_eq!(snapshot(&dwelling), before);
        }
        let err = dwelling
            .update_duct_sealing(
                "Ductless",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect_err("non-ducted target rejects");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        let err = dwelling
            .update_duct_sealing(
                "Load",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect_err("non-HVAC target rejects");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        let err = dwelling
            .update_duct_sealing(
                "Missing",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect_err("unknown target rejects");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert_eq!(snapshot(&dwelling), before);
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn duct_update_returns_effective_dse_and_records_blocker_only_on_change() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("Ducted", 0.9));
        dwelling.replay_blockers.clear();
        assert_eq!(
            dwelling
                .update_duct_sealing(
                    "Ducted",
                    DuctSealingUpdate {
                        dse: Some(0.9),
                        ..DuctSealingUpdate::default()
                    },
                )
                .expect("updating a ducted unit to its current DSE is a valid no-op"),
            0.9
        );
        assert!(
            dwelling.replay_blockers.is_empty(),
            "a no-op update on a fresh dwelling records no replay blocker"
        );
        let update = DuctSealingUpdate {
            dse: Some(0.75),
            ..DuctSealingUpdate::default()
        };
        assert_eq!(
            dwelling
                .update_duct_sealing("Ducted", update)
                .expect("the update applies"),
            0.75
        );
        assert_eq!(snapshot(&dwelling)[0].unwrap().effective_duct_dse, 0.75);
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 1);
        assert_eq!(
            dwelling
                .update_duct_sealing("Ducted", update)
                .expect("a repeated update is a valid no-op"),
            0.75
        );
        assert_eq!(
            blocker_count(&dwelling, ReplayBlocker::EquipmentChanged),
            1,
            "a no-op records no additional replay blocker"
        );
    }

    #[test]
    fn seal_all_rejects_atomically_when_any_target_fails_preparation() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("Accepts", 0.9));
        let mut rejecting = DuctStub::ducted("Rejects", 0.9);
        rejecting.fail_preparation = true;
        add(&mut dwelling, rejecting);
        add(&mut dwelling, DuctStub::non_ducted("Load"));
        dwelling.replay_blockers.clear();
        let before = snapshot(&dwelling);

        let err = dwelling
            .seal_all_ducts(DuctSealingUpdate {
                dse: Some(0.8),
                ..DuctSealingUpdate::default()
            })
            .expect_err("one target's preparation failure rejects the fleet update");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert!(err.to_string().contains("Rejects"), "{err}");
        assert!(err.to_string().contains("preparation failure"), "{err}");
        assert_eq!(snapshot(&dwelling), before);
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn seal_all_rolls_back_applied_and_failing_targets_on_unexpected_apply_error() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("First", 0.9));
        let mut failing = DuctStub::ducted("Second", 0.9);
        failing.fail_apply_after_mutation = true;
        add(&mut dwelling, failing);
        add(&mut dwelling, DuctStub::non_ducted("Load"));
        dwelling.replay_blockers.clear();
        let before = snapshot(&dwelling);

        let err = dwelling
            .seal_all_ducts(DuctSealingUpdate {
                dse: Some(0.8),
                ..DuctSealingUpdate::default()
            })
            .expect_err("the injected Phase-2 failure surfaces");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert!(err.to_string().contains("Second"), "{err}");
        assert_eq!(
            snapshot(&dwelling),
            before,
            "every applied target is restored"
        );
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn rollback_hook_errors_still_restore_every_duct_target() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("First", 0.9));
        let mut failing = DuctStub::ducted("Second", 0.9);
        failing.fail_apply_after_mutation = true;
        failing.rollback = StubRollback::RestoredWithHookError;
        add(&mut dwelling, failing);
        dwelling.replay_blockers.clear();
        let before = snapshot(&dwelling);

        let err = dwelling
            .seal_all_ducts(DuctSealingUpdate {
                dse: Some(0.8),
                ..DuctSealingUpdate::default()
            })
            .expect_err("the original apply failure surfaces");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert!(err.to_string().contains("injected apply failure"), "{err}");
        assert_eq!(snapshot(&dwelling), before);
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
        dwelling
            .save_checkpoint()
            .expect("a restored hook error does not poison the dwelling");
    }

    #[test]
    fn corrupted_rollback_latches_the_dwelling_failed() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("First", 0.9));
        let mut failing = DuctStub::ducted("Second", 0.9);
        failing.fail_apply_after_mutation = true;
        failing.rollback = StubRollback::Corrupted;
        add(&mut dwelling, failing);

        let err = dwelling
            .seal_all_ducts(DuctSealingUpdate {
                dse: Some(0.8),
                ..DuctSealingUpdate::default()
            })
            .expect_err("the rollback failure surfaces");
        assert!(matches!(err, HaresError::DwellingCorrupted(_)), "{err:?}");
        let terminal = dwelling
            .save_checkpoint()
            .expect_err("a corrupted dwelling cannot checkpoint its partial state");
        assert!(
            matches!(terminal, HaresError::Simulation(_)),
            "{terminal:?}"
        );
    }

    #[test]
    fn seal_all_changes_only_ducted_units_and_filters_no_ops() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, DuctStub::ducted("Heater", 0.9));
        add(&mut dwelling, DuctStub::non_ducted("Load"));
        add(&mut dwelling, DuctStub::ducted("Cooler", 0.9));
        dwelling.replay_blockers.clear();
        assert_eq!(
            dwelling
                .seal_all_ducts(DuctSealingUpdate {
                    dse: Some(0.9),
                    ..DuctSealingUpdate::default()
                })
                .expect("sealing every unit to its current DSE is a valid no-op"),
            0
        );
        assert!(
            dwelling.replay_blockers.is_empty(),
            "a no-op fleet seal on a fresh dwelling records no replay blocker"
        );
        let update = DuctSealingUpdate {
            dse: Some(0.85),
            ..DuctSealingUpdate::default()
        };
        assert_eq!(
            dwelling
                .seal_all_ducts(update)
                .expect("both ducted units update"),
            2
        );
        assert_eq!(snapshot(&dwelling)[0].unwrap().effective_duct_dse, 0.85);
        assert_eq!(snapshot(&dwelling)[1], None);
        assert_eq!(snapshot(&dwelling)[2].unwrap().effective_duct_dse, 0.85);
        assert_eq!(
            dwelling
                .seal_all_ducts(update)
                .expect("repeating the update is a valid no-op"),
            0
        );
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 1);
    }
    #[test]
    fn duct_sealing_port_extension_reaches_every_buffer_and_allocates_nothing() {
        let mut dwelling = minimal_dwelling();
        let mut stub = DuctStub::ducted("Ducted", 0.9);
        stub.activate_ports_zone = Some(ZoneId(1));
        add(&mut dwelling, stub);
        let mut result = super::super::StepResult::default();
        dwelling
            .step_into(&mut result)
            .expect("the pre-update step settles the buffers");
        assert!(!dwelling.ports.humidity.iter().any(|h| h.zone == ZoneId(1)));
        let dse = dwelling
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the update applies and declares new ports");
        assert_eq!(dse, 0.8);
        assert!(dwelling.ports.thermal.iter().any(|t| t.zone == ZoneId(1)));
        assert!(dwelling.ports.humidity.iter().any(|h| h.zone == ZoneId(1)));
        assert_eq!(
            dwelling
                .ports
                .thermal
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            dwelling
                .rollback_ports
                .thermal
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            "the extension reaches ports and rollback_ports identically"
        );
        assert_eq!(
            dwelling
                .ports
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            dwelling
                .rollback_ports
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            "the extension reaches ports and rollback_ports identically"
        );
        #[cfg(feature = "observe")]
        {
            assert_eq!(
                dwelling
                    .ports
                    .humidity
                    .iter()
                    .map(|acc| acc.zone)
                    .collect::<Vec<_>>(),
                dwelling
                    .port_snapshot_buf
                    .humidity
                    .iter()
                    .map(|acc| acc.zone)
                    .collect::<Vec<_>>(),
                "the extension reaches port_snapshot_buf identically"
            );
        }

        dwelling
            .step_into(&mut result)
            .expect("the settle step fills the extended layout");
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        for _ in 0..6 {
            dwelling
                .step_into(&mut result)
                .expect("the measured steady-state step");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        assert_eq!(
            after,
            before,
            "steps after a live duct-sealing port extension allocated {} times",
            after.saturating_sub(before)
        );
    }
    #[test]
    fn restored_sealed_duct_ports_extend_and_step_allocation_free() {
        let mut source = minimal_dwelling();
        let mut stub = DuctStub::ducted("Ducted", 0.9);
        stub.activate_ports_zone = Some(ZoneId(1));
        add(&mut source, stub);
        install_splitter_loop(&mut source);
        let mut result = super::super::StepResult::default();
        source
            .step_into(&mut result)
            .expect("the source pre-update step");
        source
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the source seals and declares new ports");
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restored = minimal_dwelling();
        let mut stub = DuctStub::ducted("Ducted", 0.9);
        stub.activate_ports_zone = Some(ZoneId(1));
        add(&mut restored, stub);
        install_splitter_loop(&mut restored);
        assert!(
            !restored.ports.humidity.iter().any(|h| h.zone == ZoneId(1)),
            "the restore target starts without the sealed unit's humidity slot"
        );
        let runtime = restored.save_runtime_state();
        let prepared = restored
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the checkpoint restore prepares");
        let before_commit = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        restored.commit_prepared_restore(prepared);
        let after_commit = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        assert_eq!(
            after_commit,
            before_commit,
            "committing a restored duct-port extension allocated {} times",
            after_commit.saturating_sub(before_commit)
        );
        assert!(
            restored.ports.humidity.iter().any(|h| h.zone == ZoneId(1)),
            "the restore must extend the humidity slot from live equipment"
        );
        assert_eq!(
            restored
                .ports
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            restored
                .rollback_ports
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            "the restore extension reaches rollback_ports identically"
        );
        #[cfg(feature = "observe")]
        assert_eq!(
            restored
                .ports
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            restored
                .port_snapshot_buf
                .humidity
                .iter()
                .map(|acc| acc.zone)
                .collect::<Vec<_>>(),
            "the restore extension reaches port_snapshot_buf identically"
        );

        // One settle step fills the restored buffers' atomically extended
        // layout and the next fills the restore-invalidated telemetry cache;
        // the steady state after them must allocate nothing.
        for _ in 0..2 {
            restored
                .step_into(&mut result)
                .expect("the settle step fills the restored layout");
        }
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        for _ in 0..4 {
            restored
                .step_into(&mut result)
                .expect("the measured post-restore step");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the core test binary installs the counting allocator");
        assert_eq!(
            after,
            before,
            "steps after a restored duct-sealing port extension allocated {} times",
            after.saturating_sub(before)
        );
    }

    #[test]
    fn restored_port_extension_does_not_restore_failed_step_port_values() {
        let mut source = minimal_dwelling();
        let mut stub = DuctStub::ducted("Ducted", 0.9);
        stub.activate_ports_zone = Some(ZoneId(1));
        add(&mut source, stub);
        source
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the source activates the port extension");
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restored = minimal_dwelling();
        let mut stub = DuctStub::ducted("Ducted", 0.9);
        stub.activate_ports_zone = Some(ZoneId(1));
        add(&mut restored, stub);
        restored.ports.electrical.load_power_w = 123.0;
        restored.terminal_error = Some(HaresError::Simulation(
            "the attempted step failed after publishing partial ports".to_string(),
        ));
        let runtime = restored.save_runtime_state();
        let prepared = restored
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the checkpoint restore prepares");
        restored.commit_prepared_restore(prepared);

        assert_eq!(
            restored.ports.electrical.load_power_w, 0.0,
            "installing the extended layout must not reintroduce the failed step's partial ports"
        );
    }

    fn scoped_failing_stub() -> DuctStub {
        let mut stub = DuctStub::ducted("Ducted", 0.9)
            .declared_only()
            .writing_and_failing(ZoneId(1), 1_000.0, 0.001);
        stub.activate_ports_zone = Some(ZoneId(1));
        stub
    }

    fn slot_provider() -> DuctStub {
        let mut provider = DuctStub::non_ducted("SlotProvider");
        provider.ports = vec![
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::humidity(ZoneId(1)),
        ];
        provider
    }

    fn assert_zone_ports_rolled_back(dwelling: &Dwelling, zone: ZoneId) {
        let thermal = dwelling
            .ports
            .thermal
            .iter()
            .find(|acc| acc.zone == zone)
            .unwrap_or_else(|| panic!("the extended layout must carry thermal {zone:?}"));
        assert_eq!(
            thermal.total_gain_w(),
            0.0,
            "the scoped failure's thermal write must be rolled back"
        );
        let humidity = dwelling
            .ports
            .humidity
            .iter()
            .find(|acc| acc.zone == zone)
            .unwrap_or_else(|| panic!("the extended layout must carry humidity {zone:?}"));
        assert_eq!(
            humidity.moisture_mass_flow_kg_s, 0.0,
            "the scoped failure's humidity write must be rolled back"
        );
    }

    fn assert_declared_port_scope_cached(dwelling: &Dwelling, name: &str) {
        let index = dwelling
            .equipment
            .iter()
            .position(|eq| eq.descriptor().name == name)
            .unwrap_or_else(|| panic!("equipment '{name}' is in the roster"));
        assert!(
            dwelling.roster.equipment_step_caches[index]
                .port_scope()
                .is_some(),
            "'{name}' must use its declared-port scope rather than the full-table fallback"
        );
    }

    #[test]
    fn duct_sealing_extension_refreshes_scoped_ports_for_rollback() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, scoped_failing_stub());
        dwelling
            .step()
            .expect("the pre-update step succeeds before the unit declares ports");
        dwelling.sim_config.max_consecutive_step_failures = 0;
        dwelling
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the update activates the unit's thermal and humidity ports");
        assert_declared_port_scope_cached(&dwelling, "Ducted");
        dwelling
            .step()
            .expect_err("the scoped failing step surfaces the zero failure budget");
        assert_zone_ports_rolled_back(&dwelling, ZoneId(1));
        assert_eq!(dwelling.health().port_rollbacks, 1);
    }

    #[test]
    fn duct_sealing_reusing_existing_slots_refreshes_scoped_ports_for_rollback() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, slot_provider());
        add(&mut dwelling, scoped_failing_stub());
        dwelling.step().expect("the pre-update step succeeds");
        let layout_before = (dwelling.ports.thermal.len(), dwelling.ports.humidity.len());
        dwelling.sim_config.max_consecutive_step_failures = 0;
        dwelling
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the update declares the unit's ports on the existing slots");
        assert_eq!(
            (dwelling.ports.thermal.len(), dwelling.ports.humidity.len(),),
            layout_before,
            "the update reuses the slot provider's existing zone slots"
        );
        assert_declared_port_scope_cached(&dwelling, "Ducted");
        dwelling
            .step()
            .expect_err("the scoped failing step surfaces the zero failure budget");
        assert_zone_ports_rolled_back(&dwelling, ZoneId(1));
        assert_eq!(dwelling.health().port_rollbacks, 1);
    }

    fn assert_checkpoint_restore_refreshes_scoped_ports(preexisting_slots: bool) {
        let mut source = minimal_dwelling();
        if preexisting_slots {
            add(&mut source, slot_provider());
        }
        add(&mut source, scoped_failing_stub());
        source.step().expect("the source pre-update step");
        source
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the source activates the unit's ports");
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restored = minimal_dwelling();
        if preexisting_slots {
            add(&mut restored, slot_provider());
        }
        add(&mut restored, scoped_failing_stub());
        let runtime = restored.save_runtime_state();
        let prepared = restored
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the checkpoint restore prepares");
        restored.commit_prepared_restore(prepared);
        restored.sim_config.max_consecutive_step_failures = 0;
        assert_declared_port_scope_cached(&restored, "Ducted");

        restored
            .step()
            .expect_err("the restored scoped failing step surfaces the zero failure budget");
        assert_zone_ports_rolled_back(&restored, ZoneId(1));
        assert_eq!(restored.health().port_rollbacks, 1);
    }

    #[test]
    fn checkpoint_restore_refreshes_scoped_ports_when_layout_extends() {
        assert_checkpoint_restore_refreshes_scoped_ports(false);
    }

    #[test]
    fn checkpoint_restore_refreshes_scoped_ports_when_slot_preexists() {
        assert_checkpoint_restore_refreshes_scoped_ports(true);
    }

    #[test]
    fn unchanged_checkpoint_restore_reuses_the_live_step_caches() {
        let mut source = minimal_dwelling();
        add(&mut source, slot_provider());
        add(&mut source, scoped_failing_stub());
        source.step().expect("the source pre-update step");
        source
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the source activates the unit's ports");
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut target = minimal_dwelling();
        add(&mut target, slot_provider());
        add(&mut target, scoped_failing_stub());
        target.step().expect("the target pre-update step");
        target
            .update_duct_sealing(
                "Ducted",
                DuctSealingUpdate {
                    dse: Some(0.8),
                    ..DuctSealingUpdate::default()
                },
            )
            .expect("the target matches the restored scope inputs");
        assert_declared_port_scope_cached(&target, "Ducted");
        let caches_before = target.roster.equipment_step_caches.as_ptr();

        let runtime = target.save_runtime_state();
        let prepared = target
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the unchanged restore prepares");
        target.commit_prepared_restore(prepared);

        assert_eq!(
            target.roster.equipment_step_caches.as_ptr(),
            caches_before,
            "an unchanged restore must keep the live step-cache allocation instead of rebuilding it"
        );
        assert_declared_port_scope_cached(&target, "Ducted");
    }
}
