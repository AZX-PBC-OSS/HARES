//! Transactional first-law state continuity for live equipment replacement.
//!
//! `StateTransferPolicy::Fresh` leaves the replacement's configured initial
//! state untouched, preserving the legacy replacement contract. Under
//! `StateTransferPolicy::Preserve`, the evicted equipment's typed continuity
//! state is captured and applied to the initialized replacement during
//! preparation, before any roster, schedule, actor, or identity mutation
//! commits; capture, validation, or application failure rejects the candidate
//! and leaves the live dwelling bitwise unchanged.

use std::collections::HashSet;

use hares_equipment::{Equipment, StateTransferPolicy};
use hares_types::{HaresError, ThermostatAxes, ThermostatAxis};

use crate::Actor;
use crate::resolved::ResolvedEquipment;

use super::Result;

/// Captures `donor`'s continuity state and applies it to the initialized
/// `replacement` when `policy` is [`StateTransferPolicy::Preserve`]. A no-op
/// under `Fresh`.
///
/// # Errors
///
/// [`HaresError::Equipment`] when the donor has no continuity contract, the
/// replacement does not support the captured state domain, or the replacement
/// rejects the state (out of range, incompatible schedule source, etc.).
pub(super) fn transfer_continuity_state(
    donor: &dyn Equipment,
    replacement: &mut dyn Equipment,
    policy: StateTransferPolicy,
) -> Result<()> {
    if policy == StateTransferPolicy::Fresh {
        return Ok(());
    }
    let donor_descriptor = donor.descriptor();
    let donor_name = donor_descriptor.name.clone();
    let state = donor.capture_continuity_state().ok_or_else(|| {
        HaresError::Equipment(format!(
            "equipment '{donor_name}' ({}) does not support state continuity under \
             StateTransferPolicy::Preserve",
            donor_descriptor.equipment_type
        ))
    })?;
    replacement.apply_continuity_state(&state).map_err(|err| {
        HaresError::Equipment(format!(
            "equipment '{}' cannot preserve continuity from '{donor_name}': {err}",
            replacement.descriptor().name
        ))
    })
}

/// Copies the donor's resolved heating/cooling setpoint provenance onto
/// `entry` on the axes `donor_axes` and `replacement_axes` both serve under
/// [`StateTransferPolicy::Preserve`]. An axis either side does not serve
/// keeps the replacement's own resolved provenance.
pub(super) fn apply_preserved_hvac_provenance(
    entry: &mut ResolvedEquipment,
    previous: &ResolvedEquipment,
    donor_axes: Option<ThermostatAxes>,
    replacement_axes: Option<ThermostatAxes>,
    policy: StateTransferPolicy,
) {
    if policy != StateTransferPolicy::Preserve {
        return;
    }
    let (Some(donor_axes), Some(replacement_axes)) = (donor_axes, replacement_axes) else {
        return;
    };
    if donor_axes.serves(ThermostatAxis::Heating)
        && replacement_axes.serves(ThermostatAxis::Heating)
    {
        entry.heating_setpoint = previous.heating_setpoint.clone();
    }
    if donor_axes.serves(ThermostatAxis::Cooling)
        && replacement_axes.serves(ThermostatAxis::Cooling)
    {
        entry.cooling_setpoint = previous.cooling_setpoint.clone();
    }
}

/// The outgoing auto-registered built-in actors whose state a rebuilt actor
/// takes over under [`StateTransferPolicy::Preserve`]. `Fresh` returns an
/// empty slice so a rebuilt built-in actor starts fresh, preserving the
/// legacy replacement behavior.
pub(super) fn rebuilt_actor_predecessors<'a>(
    actors: &'a [Box<dyn Actor>],
    keep: &[bool],
    auto_registered_actor_names: &HashSet<String>,
    policy: StateTransferPolicy,
) -> Vec<&'a dyn Actor> {
    if policy != StateTransferPolicy::Preserve {
        return Vec::new();
    }
    actors
        .iter()
        .zip(keep)
        .filter(|(actor, keep)| !**keep && auto_registered_actor_names.contains(actor.name()))
        .map(|(actor, _)| actor.as_ref())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use hares_control::DispatchRequest;
    use hares_equipment::{
        Equipment, EquipmentConfig, EquipmentContinuityState, WaterHeaterContinuityState,
    };
    use hares_types::{
        ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse, EnvironmentState,
        EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
        PortDeclaration, PortSlots, ResolvedParameter, Telemetry, TelemetryField,
    };

    use super::{StateTransferPolicy, rebuilt_actor_predecessors, transfer_continuity_state};
    use crate::Actor;

    fn descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(1),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("ContinuityTestEquipment"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::empty(),
            telemetry_fields: vec![TelemetryField::ratio("probe", "probe")],
            zone_type: None,
        }
    }

    struct ContinuityEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        captured: Option<EquipmentContinuityState>,
        applied: Arc<Mutex<Vec<EquipmentContinuityState>>>,
    }

    impl ContinuityEquipment {
        fn new(
            name: &str,
            captured: Option<EquipmentContinuityState>,
        ) -> (Self, Arc<Mutex<Vec<EquipmentContinuityState>>>) {
            let applied = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    descriptor: descriptor(name),
                    telemetry: Telemetry::with_capacity(1),
                    core_output: CoreOutput::default(),
                    captured,
                    applied: Arc::clone(&applied),
                },
                applied,
            )
        }
    }

    impl Equipment for ContinuityEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            self.telemetry.insert("probe", 0.0);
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
        ) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(Vec::new())
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn resolved_parameters(&self) -> Vec<ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> std::result::Result<(), HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn capture_continuity_state(&self) -> Option<EquipmentContinuityState> {
            self.captured.clone()
        }

        fn apply_continuity_state(
            &mut self,
            state: &EquipmentContinuityState,
        ) -> std::result::Result<(), HaresError> {
            self.applied
                .lock()
                .expect("applied lock")
                .push(state.clone());
            Ok(())
        }
    }

    fn water_heater_state() -> EquipmentContinuityState {
        EquipmentContinuityState::WaterHeater(WaterHeaterContinuityState {
            mean_tank_temp_c: 55.0,
            draw_source_state: None,
            mains_source_state: None,
            appliance_draw_source_state: None,
        })
    }

    #[test]
    fn state_transfer_fresh_leaves_replacement_untouched_even_when_donor_has_state() {
        let (donor, _) = ContinuityEquipment::new("Donor", Some(water_heater_state()));
        let (mut replacement, applied) = ContinuityEquipment::new("Replacement", None);
        transfer_continuity_state(&donor, &mut replacement, StateTransferPolicy::Fresh)
            .expect("Fresh is a no-op");
        assert!(applied.lock().expect("applied lock").is_empty());
    }

    #[test]
    fn state_transfer_preserve_applies_captured_state_to_replacement() {
        let (donor, _) = ContinuityEquipment::new("Donor", Some(water_heater_state()));
        let (mut replacement, applied) = ContinuityEquipment::new("Replacement", None);
        transfer_continuity_state(&donor, &mut replacement, StateTransferPolicy::Preserve)
            .expect("Preserve applies the captured state");
        let applied = applied.lock().expect("applied lock");
        assert_eq!(applied.as_slice(), [water_heater_state()]);
    }

    #[test]
    fn state_transfer_preserve_rejects_unsupported_donor_and_cross_domain_target() {
        let (donor, _) = ContinuityEquipment::new("Plain Donor", None);
        let (mut replacement, _) = ContinuityEquipment::new("Plain Replacement", None);
        let err =
            transfer_continuity_state(&donor, &mut replacement, StateTransferPolicy::Preserve)
                .expect_err("a donor with no continuity contract fails closed");
        let text = err.to_string();
        assert!(
            text.contains("Plain Donor") && text.contains("does not support state continuity"),
            "unsupported donor error names the donor: {text}"
        );

        let mut target = crate::dwelling::testing::TestEquipment::new(
            "Plain Target",
            ControlCapabilities::empty(),
        );
        let (donor, _) = ContinuityEquipment::new("Water Donor", Some(water_heater_state()));
        let err = transfer_continuity_state(&donor, &mut target, StateTransferPolicy::Preserve)
            .expect_err("a water-heater state cannot apply to an unsupported class");
        let text = err.to_string();
        assert!(
            text.contains("Plain Target") && text.contains("does not support water heater"),
            "cross-domain error names the target and state domain: {text}"
        );
    }

    struct NamedActor {
        name: String,
    }

    impl Actor for NamedActor {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}
    }

    #[test]
    fn state_transfer_actor_takeover_runs_only_for_evicted_auto_actors_under_preserve() {
        let actors: Vec<Box<dyn Actor>> = vec![
            Box::new(NamedActor {
                name: "auto-evicted".to_string(),
            }),
            Box::new(NamedActor {
                name: "user-evicted".to_string(),
            }),
            Box::new(NamedActor {
                name: "auto-kept".to_string(),
            }),
        ];
        let keep = [false, false, true];
        let auto: HashSet<String> = ["auto-evicted", "auto-kept"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert!(
            rebuilt_actor_predecessors(&actors, &keep, &auto, StateTransferPolicy::Fresh)
                .is_empty()
        );
        let predecessors =
            rebuilt_actor_predecessors(&actors, &keep, &auto, StateTransferPolicy::Preserve);
        let names: Vec<&str> = predecessors.iter().map(|actor| actor.name()).collect();
        assert_eq!(names, ["auto-evicted"]);
    }
}
