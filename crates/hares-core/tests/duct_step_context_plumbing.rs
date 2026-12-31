//! Live `DuctStepContext` plumbing through the real `Dwelling` step pipeline.
//!
//! The thermal solver captures the prepared live context on every prepare
//! build and computes the same context for the lightweight call preview. The
//! step pipeline must deliver each required `Copy` context to every equipment
//! model before ideal-capacity evaluation at the main prepare, the open-window
//! latch re-prepare, and the three actor-override reconciliation re-prepares,
//! including the first step after a checkpoint restore. A spy equipment
//! records each delivery and each `ideal_target` evaluation in one ordered log
//! so the tests prove both the delivery and its ordering.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::Dwelling;
use hares_equipment::{Equipment, EquipmentConfig};
use hares_physics::duct_model::{DuctStepContext, MechanicalVentilationDirection};
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
    PortDeclaration, PortSlots, Telemetry, ZoneId,
};

mod common;

#[derive(Debug, Clone, PartialEq)]
enum SpyEvent {
    Context(DuctStepContext),
    CallPreview,
    IdealTarget,
}

type SpyLog = Arc<Mutex<Vec<SpyEvent>>>;

struct DuctContextSpy {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    log: SpyLog,
    preview_delivery: bool,
}

impl DuctContextSpy {
    fn new(log: SpyLog) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0),
                name: "Duct Context Spy".to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("DuctContextSpy"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: Vec::new(),
                zone_type: None,
            },
            telemetry: Telemetry::with_capacity(0),
            core_output: CoreOutput::default(),
            log,
            preview_delivery: false,
        }
    }

    fn with_call_preview(log: SpyLog) -> Self {
        let mut spy = Self::new(log);
        spy.descriptor.end_use = EndUse::HVAC_HEATING;
        spy.descriptor.stage = ExecutionStage::Thermal;
        spy.descriptor.zone = Some(ZoneId(1));
        spy.preview_delivery = true;
        spy
    }
}

impl Equipment for DuctContextSpy {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &[]
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        Ok(())
    }

    fn set_duct_step_context(&mut self, ctx: DuctStepContext) {
        self.log
            .lock()
            .expect("spy log lock")
            .push(SpyEvent::Context(ctx));
    }

    fn preview_hvac_call(&self, _env: &EnvironmentState) -> bool {
        if self.preview_delivery {
            self.log
                .lock()
                .expect("spy log lock")
                .push(SpyEvent::CallPreview);
        }
        self.preview_delivery
    }

    fn ideal_target(&self) -> Option<(ZoneId, f64)> {
        self.log
            .lock()
            .expect("spy log lock")
            .push(SpyEvent::IdealTarget);
        None
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        OperatingMode::Off
    }

    fn step(
        &mut self,
        _env: &EnvironmentState,
        _dt: Duration,
        _ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _state: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn apply_signal(&mut self, _signal: &ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<(), HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }
}

fn install_spy(dwelling: &mut Dwelling) -> SpyLog {
    let log: SpyLog = Arc::new(Mutex::new(Vec::new()));
    dwelling
        .add_uninitialized_equipment(Box::new(DuctContextSpy::new(Arc::clone(&log))))
        .expect("the spy equipment joins the roster");
    log
}

fn install_call_preview_spy(dwelling: &mut Dwelling) -> SpyLog {
    let log: SpyLog = Arc::new(Mutex::new(Vec::new()));
    dwelling
        .add_uninitialized_equipment(Box::new(DuctContextSpy::with_call_preview(Arc::clone(
            &log,
        ))))
        .expect("the call-preview spy joins the roster");
    log
}

fn snapshot_events(log: &SpyLog) -> Vec<SpyEvent> {
    log.lock().expect("spy log lock").clone()
}

/// Asserts every ideal evaluation follows a context delivery, with no ideal
/// pass before the first delivery, and returns the delivered contexts. One or
/// more prepare passes may deliver their context before the ideal evaluation
/// runs, so a delivery need not be immediately followed by one.
fn assert_context_precedes_each_ideal_pass(events: &[SpyEvent]) -> Vec<DuctStepContext> {
    assert!(
        !events.is_empty(),
        "expected context deliveries and ideal evaluations, got {events:?}"
    );
    let mut contexts = Vec::new();
    let mut saw_ideal = false;
    for event in events {
        match event {
            SpyEvent::Context(ctx) => contexts.push(*ctx),
            SpyEvent::IdealTarget => {
                assert!(
                    !contexts.is_empty(),
                    "an ideal evaluation must follow a context delivery, got {events:?}"
                );
                saw_ideal = true;
            }
            SpyEvent::CallPreview => {
                panic!("unexpected call preview in the ideal pass log: {events:?}")
            }
        }
    }
    assert!(
        saw_ideal,
        "at least one ideal evaluation must follow a context delivery, got {events:?}"
    );
    contexts
}

struct HvacControlActor {
    target: DispatchTarget,
    signal: ControlSignal,
    priority: PriorityTier,
}

impl hares_core::actor::Actor for HvacControlActor {
    fn name(&self) -> &str {
        "HvacControlActor"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        out.push(DispatchRequest {
            target: self.target.clone(),
            signal: self.signal.clone(),
            priority: self.priority,
        });
    }
}

fn first_mode_overridable_indoor_hvac(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use.is_hvac()
                && eq
                    .descriptor()
                    .control_capabilities
                    .contains(ControlCapabilities::MODE_OVERRIDE)
        })
        .map(|eq| eq.descriptor().name.clone())
        .expect("the fixture carries an indoor HVAC unit with mode override")
}

fn project_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a_exhaust_dwelling() -> Dwelling {
    let dir = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    Dwelling::from_hpxml(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &project_root().join("data/examples/USA_CO_Denver.epw"),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(6),
        Some(serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0}
        })),
        &project_root().join("python/hares/defaults"),
    )
    .expect("the fixture dwelling builds")
}

/// A synthetic ventilation schedule is a raw airflow configuration with no
/// typed fan direction. Its unbalanced envelope calculation must not be
/// presented to ducted equipment as a balanced mechanical baseline.
#[test]
fn scheduled_raw_ventilation_without_a_direction_stays_unknown() {
    let fixture = project_root().join("tests/fixtures/bestest/650.toml");
    let mut dwelling = Dwelling::from_toml_config(&fixture).expect("the BESTEST dwelling builds");
    dwelling
        .step()
        .expect("the scheduled ventilation step succeeds");
    assert_eq!(
        dwelling.thermal_solver().component_gains().forced_vent_m3_s,
        0.4731
    );
    let context = dwelling.thermal_solver().last_prepared_duct_step_context();
    assert_eq!(
        context.mechanical_direction,
        MechanicalVentilationDirection::Unknown
    );
    assert_eq!(context.mechanical_supply_m3_s, 0.0);
    assert_eq!(context.mechanical_exhaust_m3_s, 0.0);
}

#[test]
fn duct_context_precedes_natural_ventilation_call_preview() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        5.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let log = install_call_preview_spy(&mut dwelling);

    dwelling.step().expect("the calling step succeeds");

    let events = snapshot_events(&log);
    assert!(
        matches!(events.first(), Some(SpyEvent::Context(_))),
        "the current duct context must arrive before the call preview, got {events:?}"
    );
    assert!(
        matches!(events.get(1), Some(SpyEvent::CallPreview)),
        "the call preview must follow its current duct context, got {events:?}"
    );
}

/// A calling preview step delivers the lightweight open context before the
/// call preview, then the committing prepare's final context, while running
/// exactly one full prepare.
#[test]
fn call_step_delivers_preview_and_commit_contexts_from_one_full_prepare() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the warm-up step succeeds");
    log.lock().expect("spy log lock").clear();
    let solver = dwelling.thermal_solver();
    let prepares = solver.full_prepare_calls();
    let previews = solver.preview_duct_context_calls();
    let environment = solver.environment_evaluations();

    let result = dwelling.step().expect("the calling step succeeds");
    assert!(
        result.hvac_heating_w > 0.0,
        "the high heating setpoint forces a call"
    );

    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(
        contexts.len(),
        2,
        "the lightweight preview and the committing prepare each deliver context, got {events:?}"
    );
    assert_eq!(contexts[0], contexts[1]);
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.full_prepare_calls() - prepares, 1);
    assert_eq!(solver.preview_duct_context_calls() - previews, 1);
    assert_eq!(solver.environment_evaluations() - environment, 1);
    assert_eq!(solver.last_prepared_duct_step_context(), contexts[1]);
}

#[test]
fn main_prepare_delivers_context_before_ideal_evaluation() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        5.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the idle step succeeds");
    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(
        contexts.len(),
        2,
        "the idle lightweight preview and committing prepare each deliver context, got {events:?}"
    );
    assert_eq!(contexts[0], contexts[1]);
    assert_eq!(
        contexts[0],
        dwelling.thermal_solver().last_prepared_duct_step_context()
    );
    assert_eq!(
        contexts[0].mechanical_direction,
        MechanicalVentilationDirection::Balanced
    );
    assert_eq!(contexts[0].mechanical_supply_m3_s, 0.0);
    assert_eq!(contexts[0].mechanical_exhaust_m3_s, 0.0);
}

/// An idle lightweight preview step still delivers the committing prepare's
/// context, including its nonzero mechanical baseline, after the preview
/// context. The two deliveries match and the step runs one full prepare.
#[test]
fn idle_step_delivers_preview_and_commit_contexts_with_nonzero_mechanical_baseline() {
    let mut dwelling = cz4a_exhaust_dwelling();
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the held-off idle step succeeds");
    log.lock().expect("spy log lock").clear();
    let solver = dwelling.thermal_solver();
    let prepares = solver.full_prepare_calls();
    let previews = solver.preview_duct_context_calls();

    let result = dwelling.step().expect("the idle step succeeds");
    assert_eq!(result.hvac_heating_w, 0.0);
    assert_eq!(result.hvac_cooling_w, 0.0);
    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(
        contexts.len(),
        2,
        "the idle lightweight preview and committing prepare each deliver context, got {events:?}"
    );
    assert_eq!(contexts[0], contexts[1]);
    let expected = 56.99 * hares_physics::constants::CFM_TO_M3_S;
    assert_eq!(
        contexts[1].mechanical_direction,
        MechanicalVentilationDirection::Exhaust
    );
    assert_eq!(contexts[1].mechanical_supply_m3_s, 0.0);
    assert!(
        (contexts[1].mechanical_exhaust_m3_s - expected).abs() < 1e-12,
        "the idle context must carry the fan's mechanical baseline {expected}, got {}",
        contexts[1].mechanical_exhaust_m3_s
    );
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.full_prepare_calls() - prepares, 1);
    assert_eq!(solver.preview_duct_context_calls() - previews, 1);
    assert_eq!(solver.last_prepared_duct_step_context(), contexts[1]);
}

#[test]
fn open_window_latch_reprepare_delivers_context_before_ideal_evaluation() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        20.0,
        27.0,
        4.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let log = install_spy(&mut dwelling);
    let mut saw_reprepare = None;
    for step in 0..48 {
        log.lock().expect("spy log lock").clear();
        dwelling.step().expect("the mid-band step succeeds");
        let events = snapshot_events(&log);
        let contexts = events
            .iter()
            .filter(|event| matches!(event, SpyEvent::Context(_)))
            .count();
        if contexts >= 3 {
            saw_reprepare = Some((step, events));
            break;
        }
    }
    let (_step, events) =
        saw_reprepare.expect("an ideal mid-band delivery must latch and re-prepare");
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(contexts.len(), 3);
    assert_eq!(
        contexts[2],
        dwelling.thermal_solver().last_prepared_duct_step_context()
    );
}

#[test]
fn actor_forced_off_reopens_and_delivers_context_before_ideal_evaluation() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(HvacControlActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the forcing actor registers");
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the forced-off step succeeds");
    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert!(
        contexts.len() >= 2,
        "the forced-off reconciliation must deliver context at every prepare pass, got {}",
        contexts.len()
    );
    assert_eq!(
        contexts.last().copied(),
        Some(dwelling.thermal_solver().last_prepared_duct_step_context())
    );
}

#[test]
fn actor_forced_on_closes_and_delivers_context_before_ideal_evaluation() {
    let mut dwelling = cz4a_exhaust_dwelling();
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the held-off step succeeds");
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the held-off unit leaves the windows open"
    );

    log.lock().expect("spy log lock").clear();
    dwelling
        .add_actor(Box::new(HvacControlActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingHP,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the forcing actor registers");
    dwelling.step().expect("the forced-on step succeeds");
    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(contexts.len(), 3);
    assert_eq!(
        contexts[2].mechanical_direction,
        MechanicalVentilationDirection::Exhaust
    );
    assert_eq!(
        contexts[2],
        dwelling.thermal_solver().last_prepared_duct_step_context()
    );
}

#[test]
fn midband_setpoint_change_reprepare_delivers_context_before_ideal_evaluation() {
    let mut dwelling = common::synthetic_natural_ventilation_dwelling(
        5.0,
        39.0,
        4.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(HvacControlActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(14.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::UserOverride,
        }))
        .expect("the setpoint actor registers");
    let log = install_spy(&mut dwelling);
    dwelling
        .step()
        .expect("the mid-band setpoint step succeeds");
    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(contexts.len(), 4);
    assert_eq!(
        contexts[3],
        dwelling.thermal_solver().last_prepared_duct_step_context()
    );
}

/// With multiple HPXML ventilation fans, the duct baseline must use the same
/// first fan the envelope resolver selects, not whichever fan is last in the
/// equipment roster.
#[test]
fn multiple_fans_use_the_envelopes_first_fan_flow() {
    let dir = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let xml = std::fs::read_to_string(dir.join("building.xml"))
        .expect("the exhaust-fan fixture reads")
        .replacen(
            "</VentilationFan>",
            "</VentilationFan><VentilationFan>\
             <SystemIdentifier id='SecondVentilationFan'/>\
             <FanType>exhaust only</FanType>\
             <RatedFlowRate>113.98</RatedFlowRate>\
             <HoursInOperation>24.0</HoursInOperation>\
             <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
             <IsSharedSystem dataSource='software'>false</IsSharedSystem>\
             <FanPower>39.90</FanPower>\
             </VentilationFan>",
            1,
        );
    let temp = tempfile::tempdir().expect("the two-fan fixture directory creates");
    let hpxml = temp.path().join("building.xml");
    std::fs::write(&hpxml, xml).expect("the two-fan fixture writes");
    let mut dwelling = Dwelling::from_hpxml(
        &hpxml,
        &dir.join("schedule.csv"),
        &project_root().join("data/examples/USA_CO_Denver.epw"),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(6),
        None,
        &project_root().join("python/hares/defaults"),
    )
    .expect("the two-fan dwelling builds");
    let log = install_spy(&mut dwelling);
    dwelling.step().expect("the two-fan step succeeds");

    let events = snapshot_events(&log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    let expected = 56.99 * hares_physics::constants::CFM_TO_M3_S;
    for context in contexts {
        assert_eq!(context.mechanical_supply_m3_s, 0.0);
        assert!(
            (context.mechanical_exhaust_m3_s - expected).abs() < 1e-12,
            "the duct baseline must use the envelope's first fan flow {expected}, got {}",
            context.mechanical_exhaust_m3_s
        );
    }
}

#[test]
fn first_post_restore_step_recomputes_and_delivers_context() {
    let mut source = cz4a_exhaust_dwelling();
    let source_log = install_spy(&mut source);
    source.step().expect("the source step succeeds");
    let checkpoint = source.save_checkpoint().expect("the checkpoint saves");

    let mut target = cz4a_exhaust_dwelling();
    let target_log = install_spy(&mut target);
    target
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");

    target_log.lock().expect("spy log lock").clear();
    target.step().expect("the first post-restore step succeeds");
    let events = snapshot_events(&target_log);
    let contexts = assert_context_precedes_each_ideal_pass(&events);
    assert_eq!(
        contexts.len(),
        3,
        "the restored step must deliver its preview, committing, and latch re-prepare contexts"
    );
    let restored = contexts
        .last()
        .copied()
        .expect("the restored step delivered context");
    assert_eq!(
        restored.mechanical_direction,
        MechanicalVentilationDirection::Exhaust
    );
    assert_eq!(
        restored,
        target.thermal_solver().last_prepared_duct_step_context()
    );
    let source_events = snapshot_events(&source_log);
    let source_contexts = assert_context_precedes_each_ideal_pass(&source_events);
    assert_eq!(
        source_contexts
            .last()
            .expect("the source step delivered context")
            .mechanical_direction,
        MechanicalVentilationDirection::Exhaust
    );
}
