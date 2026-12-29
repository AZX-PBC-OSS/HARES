//! Live HVAC controller capability reads and atomic mutations.
//!
//! A controller update changes only the unit's persistent capability metadata
//! and, when explicitly named, its configured switching band. Thermal and
//! electrical solver state, RNG, clock, schedules, setpoints, active event
//! bands, and active demand-response state are untouched.

use hares_equipment::{ComponentRollback, EquipmentRollback};
use hares_types::{HaresError, HvacControllerUpdate, ReplayBlocker, ResolvedHvacController};

use super::Dwelling;

type Result<T> = std::result::Result<T, HaresError>;

/// One target that passed Phase-1 preparation and needs a pre-apply rollback
/// backup so a Phase-2 failure can restore it exactly.
struct PreparedControllerTarget {
    position: usize,
    backup: EquipmentRollback,
}

impl Dwelling {
    /// The live HVAC controller metadata and configured switching band of the
    /// equipment named `name`.
    ///
    /// Returns `Ok(None)` when the named equipment exists but is not a
    /// thermostat-owning HVAC unit.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when no equipment has the name.
    pub fn hvac_controller(&self, name: &str) -> Result<Option<ResolvedHvacController>> {
        let position = self.equipment_position(name)?;
        Ok(self.equipment[position].hvac_controller())
    }

    /// Applies an HVAC controller update to the equipment named `name`,
    /// returning whether the controller state changed.
    ///
    /// The update is validated in full before anything mutates. A valid
    /// update that already matches the unit's current controller is a no-op:
    /// it returns `Ok(false)` and records no replay blocker. An effective
    /// change refreshes the equipment's [`Self::resolved_model`] entry and
    /// records [`ReplayBlocker::EquipmentChanged`].
    ///
    /// # Errors
    ///
    /// [`HaresError::Control`] when the update is empty, when the named
    /// equipment has no HVAC controller, when the connectivity transition is
    /// unrepresentable or needs demand-response capability the unit lacks, or
    /// when the candidate band violates the current setpoint gap;
    /// [`HaresError::ThermostatBand`] when the candidate band is outside the
    /// thermostat class range; [`HaresError::Equipment`] when no equipment
    /// has the name or the pre-apply rollback snapshot cannot be captured;
    /// and [`HaresError::DwellingCorrupted`] if an unexpected Phase-2 apply
    /// failure could not be rolled back cleanly.
    pub fn update_hvac_controller(
        &mut self,
        name: &str,
        update: HvacControllerUpdate,
    ) -> Result<bool> {
        reject_empty_update(update)?;
        let position = self.equipment_position(name)?;
        let changed = self.apply_hvac_controller_updates(&[position], update)?;
        Ok(changed > 0)
    }

    /// Applies an HVAC controller update to every thermostat-owning HVAC unit
    /// in the dwelling, returning how many units changed.
    ///
    /// All targets are prepared read-only before any unit mutates, so a
    /// rejection on any one target leaves every unit, the resolved model, and
    /// the replay blockers untouched. Valid no-op targets are filtered out
    /// before mutation, so an update that changes nothing returns `Ok(0)` and
    /// records no replay blocker. An effective change refreshes every changed
    /// unit's [`Self::resolved_model`] entry and records
    /// [`ReplayBlocker::EquipmentChanged`] once.
    ///
    /// # Errors
    ///
    /// [`HaresError::Control`] when the update is empty, when a connectivity
    /// transition is unrepresentable or needs demand-response capability a
    /// target lacks, or when a candidate band violates a target's current
    /// setpoint gap; [`HaresError::ThermostatBand`] when a candidate band is
    /// outside a target's thermostat class range; [`HaresError::Equipment`]
    /// when a pre-apply rollback snapshot cannot be captured; or
    /// [`HaresError::DwellingCorrupted`] if an unexpected Phase-2 apply
    /// failure could not be rolled back cleanly.
    pub fn update_all_hvac_controllers(&mut self, update: HvacControllerUpdate) -> Result<usize> {
        reject_empty_update(update)?;
        let positions: Vec<usize> = self
            .equipment
            .iter()
            .enumerate()
            .filter_map(|(position, eq)| eq.hvac_controller().map(|_| position))
            .collect();
        self.apply_hvac_controller_updates(&positions, update)
    }

    /// The shared two-phase controller-update path: prepare every target
    /// read-only, filter no-ops, capture rollback backups for the effective
    /// targets, then apply with rollback if an unexpected error occurs.
    fn apply_hvac_controller_updates(
        &mut self,
        positions: &[usize],
        update: HvacControllerUpdate,
    ) -> Result<usize> {
        let mut changed_positions = Vec::new();
        for &position in positions {
            let eq = self.equipment[position].as_ref();
            if eq.hvac_controller().is_none() {
                return Err(HaresError::Control(format!(
                    "{}: this equipment has no HVAC controller to update",
                    eq.descriptor().name
                )));
            }
            let candidate = eq.prepare_hvac_controller_update(update)?;
            if eq.hvac_controller_update_changes(update, candidate) {
                changed_positions.push(position);
            }
        }
        if changed_positions.is_empty() {
            return Ok(0);
        }

        let mut prepared = Vec::with_capacity(changed_positions.len());
        for position in changed_positions {
            let backup = self.equipment[position].save_rollback_state()?;
            prepared.push(PreparedControllerTarget { position, backup });
        }

        let mut applied = Vec::with_capacity(prepared.len());
        for (idx, target) in prepared.iter().enumerate() {
            match self.equipment[target.position].apply_hvac_controller(update) {
                Ok(true) => applied.push(idx),
                Ok(false) => {}
                Err(err) => {
                    let failures = self.rollback_controller_targets(&prepared, &applied, Some(idx));
                    if failures.is_empty() {
                        return Err(err);
                    }
                    return Err(self.latch_corrupted(format!(
                        "HVAC controller update failed ({err}) and rollback also failed ({})",
                        failures.join("; ")
                    )));
                }
            }
        }
        if applied.is_empty() {
            return Ok(0);
        }

        debug_assert_eq!(
            self.resolved.equipment.len(),
            self.equipment.len(),
            "resolved equipment list is aligned with the live roster"
        );
        for &idx in &applied {
            let position = prepared[idx].position;
            self.resolved.equipment[position].hvac_controller =
                self.equipment[position].hvac_controller();
        }
        self.record_replay_blocker(ReplayBlocker::EquipmentChanged);
        Ok(applied.len())
    }

    /// Restores the failing target (if it was reached) and every previously
    /// applied target from its pre-apply backup. Returns one description per
    /// target whose rollback did not report a clean restore.
    fn rollback_controller_targets(
        &mut self,
        prepared: &[PreparedControllerTarget],
        applied: &[usize],
        failed: Option<usize>,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        if let Some(idx) = failed {
            self.rollback_controller_target(&prepared[idx], &mut failures);
        }
        for &idx in applied.iter().rev() {
            self.rollback_controller_target(&prepared[idx], &mut failures);
        }
        failures
    }

    fn rollback_controller_target(
        &mut self,
        target: &PreparedControllerTarget,
        failures: &mut Vec<String>,
    ) {
        let position = target.position;
        let name = self.equipment[position].descriptor().name.clone();
        match self.equipment[position].rollback_state(&target.backup) {
            ComponentRollback::Restored | ComponentRollback::RestoredWithHookError(_) => {}
            ComponentRollback::Corrupted(err) => {
                failures.push(format!("'{name}': {err}"));
            }
        }
    }

    pub(super) fn equipment_position(&self, name: &str) -> Result<usize> {
        self.equipment
            .iter()
            .position(|eq| eq.descriptor().name == name)
            .ok_or_else(|| HaresError::Equipment(format!("equipment '{name}' not found")))
    }
}

fn reject_empty_update(update: HvacControllerUpdate) -> Result<()> {
    if update.is_empty() {
        return Err(HaresError::Control(
            "an HVAC controller update must set at least one capability".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use hares_equipment::{ComponentRollback, Equipment, EquipmentConfig, EquipmentRollback};
    use hares_types::{
        ControlSignal, CoreCapabilities, CoreOutput, EndUse, EnvironmentState, EquipmentDescriptor,
        EquipmentId, ExecutionStage, FuelType, HaresError, HvacControllerConnectivity,
        HvacControllerMetadata, HvacControllerUpdate, HvacControllerWiring, OperatingMode,
        PortDeclaration, PortSlots, ReplayBlocker, ResolvedHvacController, ResolvedParameter,
        Telemetry, ZoneId,
    };

    use super::{Dwelling, Result};

    #[derive(Clone, Copy)]
    enum StubRollback {
        Restored,
        RestoredWithHookError,
        Corrupted,
    }

    struct ControllerStub {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        initialized: bool,
        controller: Option<ResolvedHvacController>,
        supports_remote_dr: bool,
        fail_apply_after_mutation: bool,
        rollback: StubRollback,
    }

    impl ControllerStub {
        fn new(
            name: &str,
            has_controller: bool,
            supports_remote_dr: bool,
            fail_apply_after_mutation: bool,
        ) -> Self {
            let controller = has_controller
                .then(|| ResolvedHvacController::new(HvacControllerMetadata::default(), 1.0));
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("ControllerStub"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: hares_types::ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                initialized: false,
                controller,
                supports_remote_dr,
                fail_apply_after_mutation,
                rollback: StubRollback::Restored,
            }
        }
    }

    impl Equipment for ControllerStub {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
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
            _dt: std::time::Duration,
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

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            serde_json::to_vec(
                &self
                    .controller
                    .map(|controller| (controller.metadata(), controller.deadband_precision_c())),
            )
            .map_err(|err| HaresError::Equipment(format!("stub save failed: {err}")))
        }

        fn load_state(&mut self, state: &[u8]) -> std::result::Result<(), HaresError> {
            let decoded: Option<(HvacControllerMetadata, f64)> = serde_json::from_slice(state)
                .map_err(|err| HaresError::Equipment(format!("stub load failed: {err}")))?;
            self.controller =
                decoded.map(|(metadata, deadband)| ResolvedHvacController::new(metadata, deadband));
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

        fn resolved_parameters(&self) -> Vec<ResolvedParameter> {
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

        fn hvac_controller(&self) -> Option<ResolvedHvacController> {
            self.controller
        }

        fn prepare_hvac_controller_update(
            &self,
            update: HvacControllerUpdate,
        ) -> Result<ResolvedHvacController> {
            let current = self.controller.ok_or_else(|| {
                HaresError::Control(format!(
                    "{}: this equipment has no HVAC controller to update",
                    self.descriptor.name
                ))
            })?;
            current.try_update(update, self.supports_remote_dr)
        }

        fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> Result<bool> {
            let current = self.controller.ok_or_else(|| {
                HaresError::Control(format!(
                    "{}: this equipment has no HVAC controller to update",
                    self.descriptor.name
                ))
            })?;
            let candidate = self.prepare_hvac_controller_update(update)?;
            if self.fail_apply_after_mutation {
                self.controller = Some(candidate);
                return Err(HaresError::Control("injected apply failure".to_string()));
            }
            if candidate == current {
                return Ok(false);
            }
            self.controller = Some(candidate);
            Ok(true)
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
duration = 120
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

    fn controller_stub(name: &str) -> ControllerStub {
        ControllerStub::new(name, true, true, false)
    }

    fn add(dwelling: &mut Dwelling, stub: ControllerStub) {
        dwelling
            .add_equipment(Box::new(stub))
            .expect("the stub joins the roster");
    }

    fn resolved_controller(dwelling: &Dwelling, position: usize) -> Option<ResolvedHvacController> {
        dwelling.resolved_model().equipment[position].hvac_controller
    }

    fn blocker_count(dwelling: &Dwelling, blocker: ReplayBlocker) -> usize {
        dwelling
            .replay_blockers
            .iter()
            .filter(|entry| **entry == blocker)
            .count()
    }

    #[test]
    fn empty_update_is_rejected_before_target_resolution() {
        let mut dwelling = minimal_dwelling();
        let err = dwelling
            .update_hvac_controller("Missing", HvacControllerUpdate::default())
            .expect_err("an empty update is rejected before lookup");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        let err = dwelling
            .update_all_hvac_controllers(HvacControllerUpdate::default())
            .expect_err("an empty fleet update is rejected");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn single_update_and_lookup_keep_resolved_metadata_in_sync() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, controller_stub("Unit"));
        add(
            &mut dwelling,
            ControllerStub::new("Load", false, false, false),
        );
        dwelling.replay_blockers.clear();

        assert!(matches!(
            dwelling.hvac_controller("Missing"),
            Err(HaresError::Equipment(_))
        ));
        assert_eq!(
            dwelling.hvac_controller("Unit").expect("lookup succeeds"),
            Some(ResolvedHvacController::new(
                HvacControllerMetadata::default(),
                1.0
            ))
        );
        assert_eq!(
            dwelling.hvac_controller("Load").expect("lookup succeeds"),
            None
        );
        let err = dwelling
            .update_hvac_controller(
                "Load",
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    ..HvacControllerUpdate::default()
                },
            )
            .expect_err("non-HVAC equipment cannot take a controller update");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");

        let update = HvacControllerUpdate {
            smart_thermostat: Some(true),
            line_voltage_controller: Some(true),
            remote_dr_addressable: Some(true),
            deadband_precision_c: Some(1.5),
        };
        assert!(
            dwelling
                .update_hvac_controller("Unit", update)
                .expect("the effective update applies")
        );
        let expected = ResolvedHvacController::new(
            HvacControllerMetadata::new(
                HvacControllerConnectivity::Smart {
                    remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
                },
                HvacControllerWiring::LineVoltage,
            ),
            1.5,
        );
        assert_eq!(dwelling.hvac_controller("Unit").unwrap(), Some(expected));
        assert_eq!(resolved_controller(&dwelling, 0), Some(expected));
        assert_eq!(resolved_controller(&dwelling, 1), None);
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 1);

        assert!(
            !dwelling
                .update_hvac_controller("Unit", update)
                .expect("a repeated update is a valid no-op"),
            "a no-op update reports no change"
        );
        assert_eq!(
            blocker_count(&dwelling, ReplayBlocker::EquipmentChanged),
            1,
            "a no-op records no additional replay blocker"
        );

        assert!(
            dwelling
                .update_hvac_controller(
                    "Unit",
                    HvacControllerUpdate {
                        smart_thermostat: Some(false),
                        ..HvacControllerUpdate::default()
                    },
                )
                .expect("a second effective update applies")
        );
        assert_eq!(
            blocker_count(&dwelling, ReplayBlocker::EquipmentChanged),
            1,
            "the category is recorded once"
        );
    }

    #[test]
    fn update_all_rejects_atomically_when_any_target_fails_preparation() {
        let mut dwelling = minimal_dwelling();
        add(
            &mut dwelling,
            ControllerStub::new("Accepts", true, true, false),
        );
        add(
            &mut dwelling,
            ControllerStub::new("Rejects", true, false, false),
        );
        dwelling.replay_blockers.clear();
        let before: Vec<_> = (0..2)
            .map(|idx| resolved_controller(&dwelling, idx))
            .collect();
        let err = dwelling
            .update_all_hvac_controllers(HvacControllerUpdate {
                remote_dr_addressable: Some(true),
                ..HvacControllerUpdate::default()
            })
            .expect_err("a target without DR capability rejects addressability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        for (idx, expected) in before.into_iter().enumerate() {
            assert_eq!(resolved_controller(&dwelling, idx), expected);
        }
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn update_all_rolls_back_applied_and_failing_targets_on_unexpected_apply_error() {
        let mut dwelling = minimal_dwelling();
        add(
            &mut dwelling,
            ControllerStub::new("First", true, true, false),
        );
        add(
            &mut dwelling,
            ControllerStub::new("Second", true, true, true),
        );
        dwelling.replay_blockers.clear();
        let before: Vec<_> = (0..2)
            .map(|idx| resolved_controller(&dwelling, idx))
            .collect();
        let err = dwelling
            .update_all_hvac_controllers(HvacControllerUpdate {
                smart_thermostat: Some(true),
                ..HvacControllerUpdate::default()
            })
            .expect_err("the injected Phase-2 failure surfaces");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        for (idx, expected) in before.into_iter().enumerate() {
            assert_eq!(
                dwelling.equipment()[idx].hvac_controller(),
                expected,
                "equipment {idx} is restored"
            );
            assert_eq!(
                resolved_controller(&dwelling, idx),
                expected,
                "resolved entry {idx} is untouched"
            );
        }
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
    }

    #[test]
    fn rollback_hook_errors_still_restore_every_controller() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, controller_stub("First"));
        let mut failing = ControllerStub::new("Second", true, true, true);
        failing.rollback = StubRollback::RestoredWithHookError;
        add(&mut dwelling, failing);
        dwelling.replay_blockers.clear();
        let before: Vec<_> = (0..2)
            .map(|idx| resolved_controller(&dwelling, idx))
            .collect();

        let err = dwelling
            .update_all_hvac_controllers(HvacControllerUpdate {
                smart_thermostat: Some(true),
                ..HvacControllerUpdate::default()
            })
            .expect_err("the original apply failure surfaces");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert!(err.to_string().contains("injected apply failure"), "{err}");
        for (idx, expected) in before.into_iter().enumerate() {
            assert_eq!(dwelling.equipment()[idx].hvac_controller(), expected);
            assert_eq!(resolved_controller(&dwelling, idx), expected);
        }
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 0);
        dwelling
            .save_checkpoint()
            .expect("a restored hook error does not poison the dwelling");
    }

    #[test]
    fn corrupted_rollback_latches_the_dwelling_failed() {
        let mut dwelling = minimal_dwelling();
        add(&mut dwelling, controller_stub("First"));
        let mut failing = ControllerStub::new("Second", true, true, true);
        failing.rollback = StubRollback::Corrupted;
        add(&mut dwelling, failing);

        let err = dwelling
            .update_all_hvac_controllers(HvacControllerUpdate {
                smart_thermostat: Some(true),
                ..HvacControllerUpdate::default()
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
    fn update_all_changes_only_hvac_units_and_filters_no_ops() {
        let mut dwelling = minimal_dwelling();
        add(
            &mut dwelling,
            ControllerStub::new("Heater", true, true, false),
        );
        add(
            &mut dwelling,
            ControllerStub::new("Load", false, false, false),
        );
        add(
            &mut dwelling,
            ControllerStub::new("Cooler", true, true, false),
        );
        dwelling.replay_blockers.clear();
        let update = HvacControllerUpdate {
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(0.5),
            ..HvacControllerUpdate::default()
        };
        assert_eq!(
            dwelling
                .update_all_hvac_controllers(update)
                .expect("both HVAC units update"),
            2
        );
        assert_eq!(
            dwelling.equipment()[0]
                .hvac_controller()
                .unwrap()
                .line_voltage_controller(),
            Some(true)
        );
        assert_eq!(resolved_controller(&dwelling, 1), None);
        assert_eq!(
            resolved_controller(&dwelling, 2),
            dwelling.equipment()[2].hvac_controller()
        );
        assert_eq!(
            dwelling
                .update_all_hvac_controllers(update)
                .expect("repeating the update is a valid no-op"),
            0
        );
        assert_eq!(blocker_count(&dwelling, ReplayBlocker::EquipmentChanged), 1);
    }
}
