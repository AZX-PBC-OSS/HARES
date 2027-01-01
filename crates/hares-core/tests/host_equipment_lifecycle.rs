//! Host-implemented equipment's lifecycle and fail-closed engine propagation.
//!
//! A host equipment reaches the engine through one of two real entrances:
//! the PyO3-free `CustomEquipmentFactory` a `DwellingBlueprint` carries, or
//! the uninitialized direct add/replace seam on a built `Dwelling`. Both
//! assign the equipment its final `EquipmentId`, inject the resolved
//! electrical service, and run `init` before the roster commits, so the
//! equipment's own initialization observes its identity and service. Once a
//! host equipment is live, a failure it reports is fail-closed: the engine
//! rolls back its partial ports, latches the run's end, and returns
//! immediately, bypassing the built-in step-failure budget.
//!
//! The fixture below opts into `is_host_equipment` and
//! `publishes_declared_telemetry_columns` (the two host markers) and exposes
//! a knob per failure channel, so each test drives the real assembly and
//! stepping path rather than a hand-assembled graph.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::Float64Array;
use hares_core::{Dwelling, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings};
use hares_equipment::{Equipment, EquipmentConfig};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_types::{
    BusId, ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, ElectricalService,
    EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType,
    HaresError, OperatingMode, PortContribution, PortDeclaration, PortSlots, Telemetry,
    TelemetryField, ThermalCategory, Warning, ZoneId,
};

mod common;
#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;

/// The identity and service the fixture's own `init` observed: the evidence
/// that the entrance assigned the final identity and injected the service
/// before initialization.
#[derive(Default, Debug)]
struct InitObservation {
    id: u32,
    service_at_init: Option<ElectricalService>,
    current_service: Option<ElectricalService>,
    rng_seed_at_init: Option<[u8; 32]>,
}

/// A host equipment double with a knob per failure channel. Each knob's
/// message becomes the corresponding failure's `message`; the defaults leave
/// the equipment healthy.
struct HostEquipment {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    ports: Vec<PortDeclaration>,
    electrical_service: Option<ElectricalService>,
    rng_stream: Option<hares_types::rng::RngStream>,
    observation: Arc<Mutex<InitObservation>>,
    init_error: Option<String>,
    step_error: Option<String>,
    apply_error: Option<String>,
    update_control_error: Option<String>,
    prepare_control_error: Option<String>,
    reset_error: Option<String>,
    validate_error: Option<String>,
    electrical_service_rejection: Option<String>,
    electrical_service_warning: Option<String>,
    /// Declare `ELECTRIC` but leave `core_output` empty, so the post-step
    /// core contract validation fails.
    violate_core_contract: bool,
    /// Draw from a stable random stream, so the entrance injects one.
    uses_rng: bool,
    /// Electrical power to deposit before returning the configured step error.
    step_electrical_write_w: Option<f64>,
    /// Additional port contributions deposited (in order, after the
    /// electrical write) before returning the configured step error.
    step_extra_writes: Vec<PortContribution>,
    /// Counts this equipment's `step` calls, so a test can assert a later
    /// equipment never stepped after an earlier one failed.
    step_calls: Arc<AtomicUsize>,
    pending: Option<HaresError>,
    warnings: Vec<Warning>,
}

impl HostEquipment {
    fn new(name: &str) -> Self {
        let telemetry_fields = vec![TelemetryField::power_kw(
            "heat_power",
            "host electric power",
        )];
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0),
                name: name.to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("HostEquipment"),
                zone: Some(ZoneId(1)),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::POWER_SETPOINT,
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: telemetry_fields.clone(),
                zone_type: None,
            },
            telemetry: Telemetry::from_fields(&telemetry_fields),
            core_output: CoreOutput::default(),
            ports: Vec::new(),
            electrical_service: None,
            rng_stream: None,
            observation: Arc::new(Mutex::new(InitObservation::default())),
            init_error: None,
            step_error: None,
            apply_error: None,
            update_control_error: None,
            prepare_control_error: None,
            reset_error: None,
            validate_error: None,
            electrical_service_rejection: None,
            electrical_service_warning: None,
            violate_core_contract: false,
            uses_rng: false,
            step_electrical_write_w: None,
            step_extra_writes: Vec::new(),
            step_calls: Arc::new(AtomicUsize::new(0)),
            pending: None,
            warnings: Vec::new(),
        }
    }

    fn observing(mut self, observation: Arc<Mutex<InitObservation>>) -> Self {
        self.observation = observation;
        self
    }

    fn with_step_error(mut self, message: &str) -> Self {
        self.step_error = Some(message.to_string());
        self
    }

    fn with_init_error(mut self, message: &str) -> Self {
        self.init_error = Some(message.to_string());
        self
    }

    fn with_apply_error(mut self, message: &str) -> Self {
        self.apply_error = Some(message.to_string());
        self
    }

    fn with_update_control_error(mut self, message: &str) -> Self {
        self.update_control_error = Some(message.to_string());
        self
    }

    fn with_prepare_control_error(mut self, message: &str) -> Self {
        self.prepare_control_error = Some(message.to_string());
        self
    }

    fn with_reset_error(mut self, message: &str) -> Self {
        self.reset_error = Some(message.to_string());
        self
    }

    fn with_validate_error(mut self, message: &str) -> Self {
        self.validate_error = Some(message.to_string());
        self
    }

    fn rejecting_electrical_service(mut self, message: &str) -> Self {
        self.electrical_service_rejection = Some(message.to_string());
        self
    }

    fn warning_on_electrical_service(mut self, message: &str) -> Self {
        self.electrical_service_warning = Some(message.to_string());
        self
    }

    fn violating_core_contract(mut self) -> Self {
        self.violate_core_contract = true;
        self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC;
        self
    }

    fn using_rng_stream(mut self) -> Self {
        self.uses_rng = true;
        self
    }

    fn writing_electrical_before_error(mut self, power_w: f64) -> Self {
        self.ports.push(PortDeclaration::electrical());
        self.step_electrical_write_w = Some(power_w);
        self
    }

    fn writing_additional_contribution(mut self, contribution: PortContribution) -> Self {
        self.step_extra_writes.push(contribution);
        self
    }

    fn counting_steps(mut self, counter: Arc<AtomicUsize>) -> Self {
        self.step_calls = counter;
        self
    }

    /// A thermal-stage variant, so the `prepare_control` hook is reached.
    fn thermal(mut self) -> Self {
        self.descriptor.stage = ExecutionStage::Thermal;
        self
    }

    fn host_error(&self, operation: &str, message: &str) -> HaresError {
        HaresError::HostEquipment {
            equipment: self.descriptor.name.clone(),
            operation: operation.to_string(),
            message: message.to_string(),
        }
    }
}

impl Equipment for HostEquipment {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<(), HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn set_electrical_service(&mut self, service: ElectricalService) {
        self.electrical_service = Some(service);
        let mut observed = self.observation.lock().expect("observation lock");
        observed.current_service = Some(service);
    }

    fn init(&mut self, config: &EquipmentConfig, _: &EnvironmentState) -> Result<(), HaresError> {
        self.rng_stream = config.rng_stream;
        let mut observed = self.observation.lock().expect("observation lock");
        observed.id = self.descriptor.id.0;
        observed.service_at_init = self.electrical_service;
        observed.rng_seed_at_init = config.rng_stream.map(|stream| stream.seed);
        drop(observed);
        if let Some(message) = &self.init_error {
            self.warnings.push(Warning::new(
                self.descriptor.name.as_str(),
                "host init warning",
            ));
            return Err(self.host_error("init", message));
        }
        Ok(())
    }

    fn prepare_control(&mut self, _: &EnvironmentState) {
        if let Some(message) = &self.prepare_control_error {
            self.pending = Some(self.host_error("prepare_control", message));
        }
    }

    fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
        if let Some(message) = &self.update_control_error {
            self.pending = Some(self.host_error("update_control", message));
        }
        OperatingMode::Off
    }

    fn reset_stochastic_state(&mut self) {
        if let Some(message) = &self.reset_error {
            self.pending = Some(self.host_error("reset_stochastic_state", message));
        }
    }

    fn step(
        &mut self,
        _: &EnvironmentState,
        _: Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        self.step_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(active_power_w) = self.step_electrical_write_w {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w,
                reactive_power_var: 0.0,
                bus_id: hares_types::BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
        }
        for contribution in &self.step_extra_writes {
            ports.accumulate(contribution)?;
        }
        if let Some(message) = &self.step_error {
            return Err(self.host_error("step", message));
        }
        if self.violate_core_contract {
            // ELECTRIC is declared but no electric flow is reported.
            self.core_output = CoreOutput::default();
        } else {
            self.telemetry.set("heat_power", 1_000.0);
        }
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

    fn load_state(&mut self, _: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn apply_signal(&mut self, _: &ControlSignal) -> Result<(), HaresError> {
        if let Some(message) = &self.apply_error {
            return Err(self.host_error("apply_control", message));
        }
        Ok(())
    }

    fn validate_signal(&self, _: &ControlSignal) -> Result<(), HaresError> {
        if let Some(message) = &self.validate_error {
            return Err(self.host_error("validate_control", message));
        }
        Ok(())
    }

    fn validate_electrical_service(
        &self,
        _service: ElectricalService,
    ) -> Result<Vec<hares_equipment::ElectricalServiceWarning>, HaresError> {
        if let Some(message) = &self.electrical_service_rejection {
            return Err(self.host_error("validate_electrical_service", message));
        }
        Ok(self
            .electrical_service_warning
            .iter()
            .map(|message| {
                hares_equipment::ElectricalServiceWarning::new(Warning::new(
                    self.descriptor.name.as_str(),
                    message.clone(),
                ))
            })
            .collect())
    }

    fn take_pending_error(&mut self) -> Option<HaresError> {
        self.pending.take()
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn uses_rng_stream(&self) -> bool {
        self.uses_rng
    }

    fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
        self.rng_stream
            .map(|stream| hares_types::rng::RngStreamState {
                seed: stream.seed,
                stream: stream.stream,
                word_pos: 0,
            })
    }

    fn is_host_equipment(&self) -> bool {
        true
    }

    fn publishes_declared_telemetry_columns(&self) -> bool {
        true
    }
}

/// A synthetic dwelling with a verbosity-0 memory report, so a step records
/// a row and the frozen-schema point is reachable.
fn synthetic_dwelling(building_id: u32, duration_secs: u32) -> Dwelling {
    let tmp = tempfile::tempdir().expect("temp dir");
    let path = tmp.path().join("host_dwelling.toml");
    common::write_synthetic_dwelling_toml(&path, building_id, duration_secs, Some(0));
    Dwelling::from_toml_config(&path).expect("dwelling builds")
}

/// A synthetic dwelling whose step-failure budget is `budget`, so a test can
/// show a host failure ends the run on the first failure despite a generous
/// built-in budget.
fn synthetic_dwelling_with_failure_budget(building_id: u32, budget: u32) -> Dwelling {
    let tmp = tempfile::tempdir().expect("temp dir");
    let path = tmp.path().join("host_dwelling.toml");
    let toml = common::synthetic_dwelling_toml(building_id, 3600, Some(0)).replace(
        "master_seed = 0",
        &format!("master_seed = 0\nmax_consecutive_step_failures = {budget}"),
    );
    std::fs::write(&path, toml).expect("write toml");
    Dwelling::from_toml_config(&path).expect("dwelling builds")
}

/// The parity fixture's builder, the one real `DwellingBlueprintBuilder` the
/// factory tests drive.
fn fixture_builder() -> DwellingBlueprintBuilder {
    fixture_builder_with_options(Vec::new(), hares_input::Warmup::Disabled)
}

/// The parity fixture's builder with the requested reports.
fn fixture_builder_with_reports(reports: Vec<hares_input::ReportSpec>) -> DwellingBlueprintBuilder {
    fixture_builder_with_options(reports, hares_input::Warmup::Disabled)
}

/// The parity fixture's builder with the requested reports and warm-up policy.
fn fixture_builder_with_options(
    reports: Vec<hares_input::ReportSpec>,
    warmup: hares_input::Warmup,
) -> DwellingBlueprintBuilder {
    let home = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/fixtures/parity/cz4a_ashp_hpwh");
    fixture_builder_from_hpxml(
        InputSource::Path(home.join("building.xml")),
        reports,
        warmup,
    )
}

fn fixture_builder_from_hpxml(
    hpxml: InputSource,
    reports: Vec<hares_input::ReportSpec>,
    warmup: hares_input::Warmup,
) -> DwellingBlueprintBuilder {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let mut sim_config = SimulationConfig::from_toml(
        "start_time = \"2024-02-27T00:00:00-07:00\"\nduration = 7200\ntime_res = 900\nwarmup = \"disabled\"\n",
    )
    .expect("the sim config parses");
    sim_config.reports = reports;
    sim_config.warmup = warmup;
    DwellingBlueprintBuilder::from_config(DwellingConfig {
        hpxml,
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the blueprint builder builds")
}

/// The equipment the built dwelling carries under `name`, or a panic naming
/// the missing roster entry.
fn equipment_named<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .map(AsRef::as_ref)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
}

/// The message of the terminal error a later step returns once the run has
/// ended.
fn ended_message(dwelling: &mut Dwelling) -> String {
    match dwelling.step() {
        Ok(_) => panic!("the run has ended"),
        Err(err) => err.to_string(),
    }
}

/// A factory-registered host equipment joins every assembly of the blueprint
/// with a fresh object and a dwelling-assigned identity; the factory is
/// invoked once per assembly, and the blueprint records the edit.
#[test]
fn custom_equipment_factory_joins_each_assembly_with_an_assigned_identity() {
    let invocations = Arc::new(Mutex::new(0usize));
    let observation = Arc::new(Mutex::new(InitObservation::default()));
    let mut builder = fixture_builder();
    {
        let invocations = Arc::clone(&invocations);
        let observation = Arc::clone(&observation);
        builder.add_custom_equipment_factory(Arc::new(move || {
            *invocations.lock().expect("invocation lock") += 1;
            Ok(
                Box::new(HostEquipment::new("Host Boiler").observing(Arc::clone(&observation)))
                    as Box<dyn Equipment>,
            )
        }));
    }
    let blueprint = builder.freeze().expect("the blueprint freezes");

    // Two assemblies (validate and build) each invoke the factory once.
    blueprint.validate().expect("the blueprint validates");
    let dwelling = blueprint.build().expect("the dwelling builds");

    assert_eq!(
        *invocations.lock().expect("invocation lock"),
        2,
        "each assembly invokes the factory for a fresh equipment"
    );
    let equipment = equipment_named(&dwelling, "Host Boiler");
    assert_ne!(
        equipment.descriptor().id,
        EquipmentId(0),
        "the assembly assigns the host equipment a final identity"
    );
    assert!(
        dwelling
            .resolved_model()
            .equipment
            .iter()
            .any(|entry| entry.name == "Host Boiler"),
        "the host equipment is registered in the resolved model"
    );
    let observed = observation.lock().expect("observation lock");
    assert_eq!(
        observed.id,
        equipment.descriptor().id.0,
        "the factory equipment's own init observed its assigned identity"
    );
    assert!(
        observed.service_at_init.is_some(),
        "the factory equipment received the resolved electrical service before init"
    );
}

/// The HPXML panel's resolved service reaches a factory equipment before its
/// own initialization, through the same assembly path as an explicit service.
#[test]
fn hpxml_panel_service_reaches_factory_equipment_before_init() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let base = std::fs::read_to_string(home.join("building.xml")).expect("building.xml reads");
    let panels = "<ElectricPanels><ElectricPanel>\
        <SystemIdentifier id='ServicePanel'/><Voltage>240</Voltage>\
        <MaxCurrentRating>175.0</MaxCurrentRating>\
        </ElectricPanel></ElectricPanels>";
    let edited = base.replacen("</Systems>", &format!("{panels}</Systems>"), 1);
    assert_ne!(edited, base, "the fixture carries the Systems anchor");
    let mut builder = fixture_builder_from_hpxml(
        InputSource::Text(edited.into()),
        Vec::new(),
        hares_input::Warmup::Disabled,
    );
    let observation = Arc::new(Mutex::new(InitObservation::default()));
    {
        let observation = Arc::clone(&observation);
        builder.add_custom_equipment_factory(Arc::new(move || {
            Ok(
                Box::new(HostEquipment::new("Host Boiler").observing(Arc::clone(&observation)))
                    as Box<dyn Equipment>,
            )
        }));
    }

    let dwelling = builder.build().expect("the panel-rated dwelling builds");
    let expected = ElectricalService {
        main_breaker_a: Some(175),
        busbar_rating_a: None,
        ..ElectricalService::north_america_split_phase()
    };
    assert_eq!(dwelling.electrical_service(), expected);
    assert_eq!(
        observation
            .lock()
            .expect("observation lock")
            .service_at_init,
        Some(expected),
        "the equipment's init observes the HPXML-derived service, not the unrated preset"
    );
}

/// The factory-carried equipment is present in the built dwelling's catalogue
/// with its declared column at verbosity 0.
#[test]
fn factory_equipment_declared_columns_reach_the_catalogue() {
    let mut builder = fixture_builder();
    builder.add_custom_equipment_factory(Arc::new(|| {
        Ok(Box::new(HostEquipment::new("Host Boiler")) as Box<dyn Equipment>)
    }));
    let blueprint = builder.freeze().expect("the blueprint freezes");
    let catalogue = blueprint.catalogue().expect("the blueprint catalogues");
    assert!(
        catalogue
            .resolve("equipment:Host Boiler:heat_power")
            .is_some(),
        "the host equipment's declared column is in the catalogue"
    );
}

/// The factory entrance's declared telemetry reaches the real recording
/// pipeline at verbosity 0, not just the catalogue.
#[test]
fn factory_equipment_declared_columns_record_at_verbosity_zero() {
    let mut builder = fixture_builder_with_reports(vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::default(),
        destination: hares_input::Destination::Memory,
    }]);
    builder.add_custom_equipment_factory(Arc::new(|| {
        Ok(Box::new(HostEquipment::new("Host Boiler")) as Box<dyn Equipment>)
    }));
    let mut dwelling = builder.build().expect("the dwelling builds");
    dwelling.simulate().expect("the run completes");

    let batches = dwelling.flushed_batches();
    assert!(!batches.is_empty(), "the memory report retains rows");
    for batch in batches {
        let values = batch
            .column_by_name("equipment:Host Boiler:heat_power")
            .and_then(|array| array.as_any().downcast_ref::<Float64Array>())
            .expect("the host's declared column is recorded");
        assert!(
            values
                .values()
                .iter()
                .all(|value| (value - 1.0).abs() < 1e-12)
        );
    }
}

/// The uninitialized direct-add entrance assigns the final identity and
/// injects the resolved electrical service before running `init`, so the
/// equipment's own initialization observes both.
#[test]
fn add_uninitialized_equipment_assigns_identity_and_service_before_init() {
    let mut dwelling = synthetic_dwelling(4101, 600);
    let observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").observing(Arc::clone(&observation)),
        ))
        .expect("the host equipment joins");

    let registered = equipment_named(&dwelling, "Host Load").descriptor().id;
    let observed = observation.lock().expect("observation lock");
    assert_ne!(registered, EquipmentId(0), "the dwelling assigns an id");
    assert_eq!(
        observed.id, registered.0,
        "the equipment's own init observed its final identity, not the sentinel"
    );
    assert!(
        observed.service_at_init.is_some(),
        "the resolved electrical service was injected before init"
    );
}

/// The uninitialized replace entrance assigns the replacement's final
/// identity and injects the service before `init`, and the replacement takes
/// the evicted equipment's place.
#[test]
fn replace_uninitialized_equipment_assigns_identity_and_service_before_init() {
    let mut dwelling = synthetic_dwelling(4102, 600);
    dwelling
        .add_uninitialized_equipment(Box::new(HostEquipment::new("Host Load").using_rng_stream()))
        .expect("the first host equipment joins");

    let observation = Arc::new(Mutex::new(InitObservation::default()));
    let old = dwelling
        .replace_uninitialized_equipment(
            "Host Load",
            Box::new(
                HostEquipment::new("Host Load")
                    .using_rng_stream()
                    .observing(Arc::clone(&observation)),
            ),
        )
        .expect("the replacement joins");

    assert_eq!(old.descriptor().name, "Host Load");
    let registered = equipment_named(&dwelling, "Host Load").descriptor().id;
    let observed = observation.lock().expect("observation lock");
    assert_ne!(registered, EquipmentId(0), "the replacement gets an id");
    assert_eq!(
        observed.id, registered.0,
        "the replacement's own init observed its final identity"
    );
    assert!(
        observed.service_at_init.is_some(),
        "the replacement received the electrical service before init"
    );
}

/// A whole-service replacement, not only a breaker upgrade, reaches the live
/// dwelling, its resolved read-back and installed equipment without rewriting
/// launch provenance.
#[test]
fn set_electrical_service_propagates_the_whole_candidate() {
    let mut dwelling = synthetic_dwelling(4104, 600);
    let observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").observing(Arc::clone(&observation)),
        ))
        .expect("the host equipment joins");
    let candidate = ElectricalService {
        main_breaker_a: Some(63),
        busbar_rating_a: Some(80),
        ..ElectricalService::iec_single_phase_230v()
    };

    dwelling
        .set_electrical_service(candidate)
        .expect("the valid whole-service replacement applies");

    assert_eq!(dwelling.electrical_service(), candidate);
    assert_eq!(dwelling.resolved_model().electrical_service, candidate);
    assert_eq!(
        observation
            .lock()
            .expect("observation lock")
            .current_service,
        Some(candidate)
    );
    assert_eq!(
        dwelling.sim_config().grid.service,
        None,
        "the launch config remains untouched"
    );
}

/// A later roster item rejecting the candidate service aborts the whole
/// mutation before any state, warning, or replay blocker changes, even though
/// an earlier roster item would have staged an adequacy warning.
#[test]
fn electrical_service_preflight_rejects_atomically_across_the_roster() {
    let mut dwelling = synthetic_dwelling(4106, 600);
    let warmer_observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Early Warmer")
                .observing(Arc::clone(&warmer_observation))
                .warning_on_electrical_service("early adequacy warning"),
        ))
        .expect("the early equipment joins");
    let rejecter_observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Late Rejecter")
                .observing(Arc::clone(&rejecter_observation))
                .rejecting_electrical_service("incompatible branch circuit"),
        ))
        .expect("the rejecter joins");
    let _ = dwelling.take_warnings();
    let initial = dwelling.electrical_service();
    let before = dwelling
        .save_checkpoint()
        .expect("save baseline checkpoint");
    let before_blockers = dwelling.save_runtime_state().replay_blockers.clone();
    let tracing_sub = tracing_capture::WarningCapture::new("");
    let _guard = tracing_sub.install();
    let candidate = ElectricalService {
        main_breaker_a: Some(150),
        ..ElectricalService::iec_single_phase_230v()
    };

    let err = dwelling
        .set_electrical_service(candidate)
        .expect_err("the later roster item rejects the candidate service");
    assert!(
        err.to_string().contains("incompatible branch circuit"),
        "the rejection carries the rejecting equipment's cause: {err}"
    );
    assert!(
        err.to_string().contains("Late Rejecter"),
        "the rejection identifies the refusing equipment: {err}"
    );
    assert!(
        tracing_sub
            .events()
            .iter()
            .all(|ev| ev.message != "electrical service change raised an equipment warning"),
        "staged warnings must not emit tracing events when pre-flight aborts"
    );
    assert_eq!(dwelling.electrical_service(), initial);
    assert_eq!(dwelling.resolved_model().electrical_service, initial);
    assert_eq!(
        warmer_observation
            .lock()
            .expect("warmer observation")
            .current_service,
        Some(initial),
        "the early equipment keeps its live service"
    );
    assert_eq!(
        rejecter_observation
            .lock()
            .expect("rejecter observation")
            .current_service,
        Some(initial)
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("save after rejection"),
        before,
        "the rejected mutation changes no state or warning"
    );
    assert_eq!(
        dwelling.save_runtime_state().replay_blockers,
        before_blockers,
        "the rejected mutation records no replay blocker"
    );
    assert!(
        dwelling.take_warnings().is_empty(),
        "the early equipment's staged warning never reaches the warning log"
    );
}

/// An equal-service mutation is a true no-op: it does not invoke equipment
/// pre-flight, even when an installed item would reject every candidate.
#[test]
fn electrical_service_equal_candidate_skips_equipment_preflight() {
    let mut dwelling = synthetic_dwelling(4108, 600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("No-op Guard").rejecting_electrical_service("must not be called"),
        ))
        .expect("the guard joins");
    let _ = dwelling.take_warnings();
    let service = dwelling.electrical_service();
    let before = dwelling
        .save_checkpoint()
        .expect("save baseline checkpoint");
    let before_blockers = dwelling.save_runtime_state().replay_blockers.clone();

    dwelling
        .set_electrical_service(service)
        .expect("an equal service is a no-op, not an equipment validation request");

    assert_eq!(dwelling.electrical_service(), service);
    assert_eq!(
        dwelling.save_checkpoint().expect("save after no-op"),
        before,
        "the no-op leaves all checkpointed state unchanged"
    );
    assert_eq!(
        dwelling.save_runtime_state().replay_blockers,
        before_blockers,
        "the no-op records no replay blocker"
    );
    assert!(dwelling.take_warnings().is_empty());
}

/// Build a resistance water heater `EquipmentSpec` attached to the fixture's
/// living zone for live electrical-service and multi-unit tests.
fn resistance_wh_spec(
    instance_name: &str,
    element_power_w: f64,
    branch_circuit: Option<hares_equipment::BranchCircuitConfig>,
) -> hares_input::EquipmentSpec {
    let typed = EquipmentConfig::from_typed(
        instance_name.to_string(),
        "Electric Resistance Water Heater".to_string(),
        hares_equipment::ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            loop_id: None,
            zone_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            ua_w_per_k: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: Some(element_power_w),
            setpoint_c: None,
            deadband_c: None,
            initial_tank_temp_c: None,
            max_tank_temp_c: None,
            tank_nodes: None,
            avg_water_draw_l_per_day: Some(150.0),
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: Some("living space".to_string()),
            first_hour_rating_m3: None,
            element_power_w: Some(element_power_w),
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: Some("Simultaneous".to_string()),
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit,
        },
    )
    .expect("typed resistance WH config builds");
    hares_input::EquipmentSpec {
        name: "Electric Resistance Water Heater".to_string(),
        instance_name: Some(instance_name.to_string()),
        fuel_type: FuelType::Electric,
        parameters: serde_json::Map::new(),
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: Some(typed),
        system_id: None,
        related_hvac_idref: None,
        distribution_system_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
    }
}

/// A committed electrical-service mutation surfaces staged equipment warnings
/// in roster order through both `take_warnings` and structured `tracing::warn!`
/// events (preserving distinct branch-circuit event identities and numeric
/// fields) without rewriting the assembly-time resolved-model warnings.
#[test]
fn electrical_service_commit_surfaces_staged_warnings_without_rewriting_resolved_model() {
    use tracing_capture::CapturedFieldValue;

    let mut dwelling = synthetic_dwelling(4107, 600);
    for (name, message) in [
        ("First Warmer", "first adequacy warning"),
        ("Second Warmer", "second adequacy warning"),
    ] {
        dwelling
            .add_uninitialized_equipment(Box::new(
                HostEquipment::new(name).warning_on_electrical_service(message),
            ))
            .expect("the warming equipment joins");
    }
    let first_id = equipment_named(&dwelling, "First Warmer").descriptor().id;
    let second_id = equipment_named(&dwelling, "Second Warmer").descriptor().id;
    let _ = dwelling.take_warnings();
    let resolved_warnings_before = dwelling.resolved_model().warnings.clone();
    let subscriber = tracing_capture::WarningCapture::new(
        "electrical service change raised an equipment warning",
    );
    let _guard = subscriber.install();
    let candidate = ElectricalService {
        main_breaker_a: Some(150),
        ..ElectricalService::iec_single_phase_230v()
    };

    dwelling
        .set_electrical_service(candidate)
        .expect("the valid service applies");

    let warnings = dwelling.take_warnings();
    assert_eq!(warnings.len(), 2, "both staged warnings surface");
    assert_eq!(warnings[0].source.as_ref(), "First Warmer");
    assert_eq!(warnings[0].message, "first adequacy warning");
    assert_eq!(warnings[1].source.as_ref(), "Second Warmer");
    assert_eq!(warnings[1].message, "second adequacy warning");
    let generic_events = subscriber.events();
    assert_eq!(
        generic_events.len(),
        2,
        "each committed warning emits one structured tracing warn"
    );
    assert_eq!(
        generic_events[0].message,
        "electrical service change raised an equipment warning"
    );
    assert_eq!(
        generic_events[0].fields.get("equipment_id"),
        Some(&CapturedFieldValue::U64(u64::from(first_id.0)))
    );
    assert_eq!(
        generic_events[0].fields.get("equipment_name"),
        Some(&CapturedFieldValue::Text("First Warmer".to_string()))
    );
    assert_eq!(
        generic_events[0].fields.get("warning"),
        Some(&CapturedFieldValue::Text(
            "first adequacy warning".to_string()
        ))
    );
    assert_eq!(
        generic_events[1].fields.get("equipment_id"),
        Some(&CapturedFieldValue::U64(u64::from(second_id.0)))
    );
    assert_eq!(
        generic_events[1].fields.get("equipment_name"),
        Some(&CapturedFieldValue::Text("Second Warmer".to_string()))
    );
    assert_eq!(
        generic_events[1].fields.get("warning"),
        Some(&CapturedFieldValue::Text(
            "second adequacy warning".to_string()
        ))
    );
    assert_eq!(
        dwelling.resolved_model().warnings,
        resolved_warnings_before,
        "the assembly-time resolved-model warnings stay untouched"
    );
    assert_eq!(dwelling.resolved_model().electrical_service, candidate);
    assert!(
        dwelling
            .save_runtime_state()
            .replay_blockers
            .contains(&hares_types::ReplayBlocker::EquipmentChanged),
        "the committed mutation records EquipmentChanged"
    );
    drop(_guard);

    // Live commit on a real resistance water heater preserves the distinct
    // branch-overload tracing event and all numeric fields.
    let mut overload_builder = fixture_builder();
    overload_builder
        .add_equipment_spec(resistance_wh_spec(
            "Simultaneous WH",
            4_500.0,
            Some(hares_equipment::BranchCircuitConfig {
                voltage_v: None,
                breaker_a: 30,
                phase_count: Some(1),
                continuous_derate: Some(0.80),
            }),
        ))
        .expect("add simultaneous water heater");
    let mut overload_dwelling = overload_builder.build().expect("dwelling builds");
    let overload_wh_id = equipment_named(&overload_dwelling, "Simultaneous WH")
        .descriptor()
        .id;
    let _ = overload_dwelling.take_warnings();
    let overload_resolved_before = overload_dwelling.resolved_model().warnings.clone();
    let overload_capture = tracing_capture::WarningCapture::new(
        "simultaneous-element draw exceeds the branch-circuit limit",
    );
    let _overload_guard = overload_capture.install();

    overload_dwelling
        .set_electrical_service(ElectricalService::north_america_three_phase_208v())
        .expect("208Y/120 V accepts single-phase branch and stages overload warning");

    let overload_events = overload_capture.events();
    assert_eq!(
        overload_events.len(),
        1,
        "live commit emits the exact branch-overload event once"
    );
    let overload_event = &overload_events[0];
    assert_eq!(
        overload_event.message,
        "simultaneous-element draw exceeds the branch-circuit limit"
    );
    assert_eq!(
        overload_event.fields.get("equipment_id"),
        Some(&CapturedFieldValue::U64(u64::from(overload_wh_id.0)))
    );
    assert_eq!(
        overload_event.fields.get("equipment_name"),
        Some(&CapturedFieldValue::Text("Simultaneous WH".to_string()))
    );
    assert_eq!(
        overload_event.fields.get("combined_w"),
        Some(&CapturedFieldValue::F64(9_000.0))
    );
    assert_eq!(
        overload_event.fields.get("branch_limit_w"),
        Some(&CapturedFieldValue::F64(2_880.0))
    );
    assert_eq!(
        overload_event.fields.get("branch_voltage_v"),
        Some(&CapturedFieldValue::F64(120.0))
    );
    assert_eq!(
        overload_event.fields.get("branch_breaker_a"),
        Some(&CapturedFieldValue::U64(30))
    );
    assert_eq!(
        overload_dwelling.resolved_model().warnings,
        overload_resolved_before,
        "live branch-overload commit leaves assembly-time resolved warnings untouched"
    );
    drop(_overload_guard);

    // Live commit moving a branchless simultaneous water heater onto an IEC
    // service preserves the distinct IEC-unverified tracing event and fields.
    let mut iec_builder = fixture_builder();
    iec_builder
        .add_equipment_spec(resistance_wh_spec("Unverified WH", 3_000.0, None))
        .expect("add branchless simultaneous water heater");
    let mut iec_dwelling = iec_builder.build().expect("dwelling builds");
    let iec_wh_id = equipment_named(&iec_dwelling, "Unverified WH")
        .descriptor()
        .id;
    let _ = iec_dwelling.take_warnings();
    let iec_capture = tracing_capture::WarningCapture::new(
        "simultaneous-element branch-circuit adequacy is unverified: \
         no branch_circuit is configured on an IEC service",
    );
    let _iec_guard = iec_capture.install();

    iec_dwelling
        .set_electrical_service(ElectricalService::iec_single_phase_230v())
        .expect("IEC 230 V accepts branchless heater and stages unverified warning");

    let iec_events = iec_capture.events();
    assert_eq!(
        iec_events.len(),
        1,
        "live commit emits the exact IEC-unverified event once"
    );
    let iec_event = &iec_events[0];
    assert_eq!(
        iec_event.message,
        "simultaneous-element branch-circuit adequacy is unverified: \
         no branch_circuit is configured on an IEC service"
    );
    assert_eq!(
        iec_event.fields.get("equipment_id"),
        Some(&CapturedFieldValue::U64(u64::from(iec_wh_id.0)))
    );
    assert_eq!(
        iec_event.fields.get("equipment_name"),
        Some(&CapturedFieldValue::Text("Unverified WH".to_string()))
    );
    assert_eq!(
        iec_event.fields.get("combined_w"),
        Some(&CapturedFieldValue::F64(6_000.0))
    );
}

/// When a dwelling carries multiple resistance water heaters and a live
/// electrical-service mutation conflicts with one unit's branch circuit, the
/// returned error identifies the refusing unit by its descriptor name while
/// leaving the dwelling unchanged.
#[test]
fn multi_water_heater_live_service_rejection_names_the_refusing_unit() {
    let mut builder = fixture_builder();
    builder
        .add_equipment_spec(resistance_wh_spec("Primary Water Heater", 2_500.0, None))
        .expect("add primary water heater");
    builder
        .add_equipment_spec(resistance_wh_spec(
            "Secondary Water Heater",
            4_500.0,
            Some(hares_equipment::BranchCircuitConfig {
                voltage_v: Some(240.0),
                breaker_a: 30,
                phase_count: Some(1),
                continuous_derate: Some(0.80),
            }),
        ))
        .expect("add secondary water heater");
    let mut dwelling = builder.build().expect("dwelling builds");
    let first_wh_name = equipment_named(&dwelling, "Electric Resistance Water Heater #1")
        .descriptor()
        .name
        .clone();
    let second_wh_name = equipment_named(&dwelling, "Electric Resistance Water Heater #2")
        .descriptor()
        .name
        .clone();
    let before_service = dwelling.electrical_service();

    let err = dwelling
        .set_electrical_service(ElectricalService::north_america_three_phase_208v())
        .expect_err("the secondary heater's 240 V branch rejects 208Y/120 V");
    let msg = err.to_string();
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "built-in branch refusal preserves HaresError::Equipment: {err:?}"
    );
    assert!(
        msg.contains(&second_wh_name),
        "error must name the refusing water heater '{second_wh_name}': {msg}"
    );
    assert!(
        msg.contains("voltage_v"),
        "error must preserve the branch voltage cause: {msg}"
    );
    assert!(
        !msg.contains(&first_wh_name),
        "error must not misattribute the refusal to an accepting unit '{first_wh_name}': {msg}"
    );
    assert_eq!(dwelling.electrical_service(), before_service);
}

/// An electrical-service mutation reaches every installed host equipment and
/// the service later added or replaced host equipment observes at init.
#[test]
fn electrical_service_updates_reach_installed_and_later_host_equipment() {
    let mut dwelling = synthetic_dwelling(4103, 600);
    let first_observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host One").observing(Arc::clone(&first_observation)),
        ))
        .expect("the first host equipment joins");
    let initial = dwelling.electrical_service();
    assert_eq!(
        first_observation
            .lock()
            .expect("observation lock")
            .current_service,
        Some(initial)
    );

    let err = dwelling
        .upgrade_panel(0, None)
        .expect_err("an invalid panel upgrade must fail closed");
    assert!(err.to_string().contains("main_breaker_a"), "{err}");
    assert_eq!(dwelling.electrical_service(), initial);
    assert_eq!(
        first_observation
            .lock()
            .expect("observation lock")
            .current_service,
        Some(initial),
        "an invalid upgrade must not touch installed equipment state"
    );

    dwelling
        .upgrade_panel(200, None)
        .expect("the panel upgrades");
    let upgraded = dwelling.electrical_service();
    assert_eq!(upgraded.main_breaker_a, Some(200));
    assert_eq!(
        first_observation
            .lock()
            .expect("observation lock")
            .current_service,
        Some(upgraded),
        "the installed equipment receives the upgraded service atomically"
    );

    let added_observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Two").observing(Arc::clone(&added_observation)),
        ))
        .expect("a host equipment added after the upgrade joins");
    assert_eq!(
        added_observation
            .lock()
            .expect("observation lock")
            .service_at_init,
        Some(upgraded),
        "a dynamically added host equipment initializes with the live service"
    );

    dwelling
        .upgrade_panel(150, None)
        .expect("the second panel upgrade applies");
    let latest = dwelling.electrical_service();
    let replacement_observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .replace_uninitialized_equipment(
            "Host One",
            Box::new(
                HostEquipment::new("Host One").observing(Arc::clone(&replacement_observation)),
            ),
        )
        .expect("a host equipment replaced after the upgrade joins");
    assert_eq!(
        replacement_observation
            .lock()
            .expect("observation lock")
            .service_at_init,
        Some(latest),
        "a dynamically replaced host equipment initializes with the live service"
    );
    assert_eq!(
        added_observation
            .lock()
            .expect("observation lock")
            .current_service,
        Some(latest),
        "every surviving installed equipment tracks the latest upgrade"
    );
}

/// Once a step has recorded a row the frozen output schema cannot gain a host
/// equipment's declared columns, so the uninitialized entrances fail closed
/// and leave the roster unchanged.
#[test]
fn uninitialized_equipment_mutation_rejects_after_recording_started() {
    let mut dwelling = synthetic_dwelling(4103, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(HostEquipment::new("Host Load")))
        .expect("the replacement target joins before recording");
    dwelling.step().expect("the first step records a row");

    let names_before: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let add_err = dwelling
        .add_uninitialized_equipment(Box::new(HostEquipment::new("Late Host")))
        .expect_err("adding a host equipment after recording fails closed");
    assert!(
        add_err.to_string().contains("after recording has started"),
        "the rejection names the frozen schema: {add_err}"
    );
    let replace_err = match dwelling
        .replace_uninitialized_equipment("Host Load", Box::new(HostEquipment::new("Host Load")))
    {
        Ok(_) => panic!("replacing with a host equipment after recording must fail closed"),
        Err(err) => err,
    };
    assert!(
        replace_err
            .to_string()
            .contains("after recording has started"),
        "the rejection names the frozen schema: {replace_err}"
    );

    let names_after: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    assert_eq!(
        names_before, names_after,
        "a rejected host mutation leaves the roster unchanged"
    );
}

/// A host step that deposits ports and then fails leaves the shared port
/// state exactly as it was before that equipment ran.
#[test]
fn host_equipment_step_failure_rolls_back_partial_port_writes() {
    let mut dwelling = synthetic_dwelling(4116, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load")
                .with_step_error("failed after writing")
                .writing_electrical_before_error(750.0),
        ))
        .expect("the host equipment joins");
    let before = dwelling.ports.electrical_totals();

    let err = dwelling.step().expect_err("the host failure ends the run");
    assert!(matches!(err, HaresError::HostEquipment { .. }));
    let after = dwelling.ports.electrical_totals();
    assert_eq!(after.load_power_w, before.load_power_w);
    assert_eq!(after.generation_power_w, before.generation_power_w);
    assert_eq!(after.reactive_power_var, before.reactive_power_var);
    assert_eq!(
        dwelling.health().port_rollbacks,
        1,
        "the failed host contribution is rolled back and accounted for"
    );
}

/// A host equipment's failure after writing to another equipment's
/// pre-existing shared slot restores both its declared electrical slot and
/// the out-of-scope thermal slot, preserves the earlier equipment's
/// contributions, reports the exact discarded totals, and surfaces the exact
/// fail-closed error.
#[test]
fn host_equipment_step_failure_rolls_back_out_of_scope_shared_slot() {
    use tracing_capture::CapturedFieldValue;
    let mut dwelling = synthetic_dwelling(4118, 3600);
    common::add_scheduled_load(&mut dwelling, "Base Load", 300.0, BusId::MAIN, "Lighting");
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Out Of Scope")
                .with_step_error("failed after out-of-scope write")
                .writing_electrical_before_error(750.0)
                .writing_additional_contribution(PortContribution::Thermal {
                    zone: ZoneId(1),
                    sensible_gain_w: 250.0,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    category: ThermalCategory::InternalGain,
                }),
        ))
        .expect("the host equipment joins");
    let capture = tracing_capture::WarningCapture::new("rolled back port contributions");
    let _guard = capture.install();

    let err = dwelling.step().expect_err("the host failure ends the run");
    match &err {
        HaresError::HostEquipment {
            equipment,
            operation,
            message,
        } => {
            assert_eq!(equipment, "Host Out Of Scope");
            assert_eq!(operation, "step");
            assert_eq!(message, "failed after out-of-scope write");
        }
        other => panic!("expected the exact HostEquipment variant, got {other:?}"),
    }
    assert_eq!(
        dwelling.ports.electrical.load_power_w, 300.0,
        "the earlier load's electrical contribution survives the host rollback"
    );
    let thermal = dwelling
        .ports
        .thermal
        .iter()
        .find(|acc| acc.zone == ZoneId(1))
        .expect("the earlier load's zone-1 thermal accumulator exists");
    assert_eq!(
        thermal.sensible_gain_w, 150.0,
        "the earlier load's thermal contribution survives the host rollback"
    );
    assert_eq!(dwelling.health().port_rollbacks, 1);
    let events = capture.events();
    assert_eq!(events.len(), 1, "one rollback warning is emitted");
    let fields = &events[0].fields;
    assert_eq!(
        fields.get("discarded_thermal_w"),
        Some(&CapturedFieldValue::F64(250.0))
    );
    assert_eq!(
        fields.get("discarded_electrical_w"),
        Some(&CapturedFieldValue::F64(750.0))
    );
    assert_eq!(
        fields.get("discarded_electrical_kvar"),
        Some(&CapturedFieldValue::F64(0.0))
    );
    assert_eq!(
        fields.get("discarded_fuel_w"),
        Some(&CapturedFieldValue::F64(0.0))
    );
}

/// A host equipment whose `step` reports a `HostEquipment` failure ends the
/// run on the first failure regardless of the step-failure budget, and every
/// later step returns the latched end without running anything.
#[test]
fn host_equipment_step_failure_bypasses_the_failure_budget() {
    let mut dwelling = synthetic_dwelling_with_failure_budget(4104, 100);
    assert_eq!(
        dwelling.sim_config().max_consecutive_step_failures,
        100,
        "the built-in failure budget is set generously, so the test proves the bypass"
    );
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_step_error("model blew up"),
        ))
        .expect("the host equipment joins");

    let err = dwelling
        .step()
        .expect_err("the host failure ends the run immediately");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "step" && message == "model blew up"),
        "the host failure surfaces with its operation and message: {err:?}"
    );

    let ended = ended_message(&mut dwelling);
    assert!(
        ended.contains("the run ended at an earlier step"),
        "the terminal error latches: {ended}"
    );
}

/// A host equipment's `apply_control` failure aborts the dispatch pass and
/// ends the run, latched so a later step runs no equipment or actor work.
#[test]
fn host_equipment_control_failure_ends_the_run_and_latches() {
    let mut dwelling = synthetic_dwelling(4105, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_apply_error("bad signal"),
        ))
        .expect("the host equipment joins");
    dwelling.apply_control(
        "Host Load",
        ControlSignal::PowerSetpoint {
            active_power_w: 1_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let err = dwelling
        .step()
        .expect_err("the host control failure ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "apply_control" && message == "bad signal"),
        "the host control failure surfaces immediately: {err:?}"
    );
    assert!(
        ended_message(&mut dwelling).contains("the run ended at an earlier step"),
        "the terminal error latches"
    );
}

/// End-use routing has its own application loop. A host failure there is
/// terminal just as it is for a name-addressed signal.
#[test]
fn host_equipment_end_use_control_failure_ends_the_run() {
    let mut dwelling = synthetic_dwelling(4117, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_apply_error("end-use signal failed"),
        ))
        .expect("the host equipment joins");
    dwelling.queue_end_use_control(
        EndUse::OTHER,
        ControlSignal::PowerSetpoint {
            active_power_w: 1_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let err = dwelling
        .step()
        .expect_err("the end-use host control failure ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "apply_control" && message == "end-use signal failed"),
        "the end-use dispatch preserves the host cause: {err:?}"
    );
}

/// A pending error recorded by the non-`Result` `update_control` hook is
/// surfaced immediately and ends the run.
#[test]
fn host_equipment_update_control_pending_error_ends_the_run() {
    let mut dwelling = synthetic_dwelling(4106, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_update_control_error("control hook failed"),
        ))
        .expect("the host equipment joins");

    let err = dwelling.step().expect_err("the pending error ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "update_control" && message == "control hook failed"),
        "the pending error surfaces with its operation: {err:?}"
    );
    assert!(
        ended_message(&mut dwelling).contains("the run ended at an earlier step"),
        "the terminal error latches"
    );
}

/// A thermal equipment's committing control hook runs after dispatch, outside
/// the per-equipment step helper. Its pending error must stop that same step
/// before the equipment model runs.
#[test]
fn thermal_host_equipment_update_control_error_prevents_its_step() {
    let mut dwelling = synthetic_dwelling(4115, 3600);
    let step_calls = Arc::new(AtomicUsize::new(0));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Thermal")
                .thermal()
                .with_update_control_error("thermal control failed")
                .counting_steps(Arc::clone(&step_calls)),
        ))
        .expect("the thermal host equipment joins");

    let err = dwelling
        .step()
        .expect_err("the post-dispatch control failure ends the step");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "update_control" && message == "thermal control failed"),
        "the post-dispatch pending error surfaces immediately: {err:?}"
    );
    assert_eq!(
        step_calls.load(Ordering::SeqCst),
        0,
        "the equipment model does not run after its control hook failed"
    );
}

/// A pending error recorded by the non-`Result` `prepare_control` hook of a
/// thermal equipment is surfaced immediately and ends the run.
#[test]
fn host_equipment_prepare_control_pending_error_ends_the_run() {
    let mut dwelling = synthetic_dwelling(4107, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Thermal")
                .thermal()
                .with_prepare_control_error("prepare failed"),
        ))
        .expect("the thermal host equipment joins");

    let err = dwelling.step().expect_err("the pending error ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "prepare_control" && message == "prepare failed"),
        "the prepare_control pending error surfaces: {err:?}"
    );
    assert!(
        ended_message(&mut dwelling).contains("the run ended at an earlier step"),
        "the terminal error latches"
    );
}

/// A post-step core/port contract violation on a host equipment wraps as a
/// `HostEquipment { operation: "validate_step" }` error and ends the run.
#[test]
fn host_equipment_step_contract_violation_wraps_as_validate_step() {
    let mut dwelling = synthetic_dwelling(4108, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").violating_core_contract(),
        ))
        .expect("the host equipment joins");

    let err = dwelling
        .step()
        .expect_err("the contract violation ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, .. }
            if operation == "validate_step"),
        "the post-step contract violation wraps as a host validate_step failure: {err:?}"
    );
    assert!(
        ended_message(&mut dwelling).contains("the run ended at an earlier step"),
        "the terminal error latches"
    );
}

/// A host equipment whose output fails the post-step contract after it wrote
/// ports gets the same rollback as a direct step failure: the invalid step's
/// contribution must not leak into the shared buses.
#[test]
fn host_equipment_step_contract_violation_rolls_back_partial_port_writes() {
    let mut dwelling = synthetic_dwelling(4118, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load")
                .violating_core_contract()
                .writing_electrical_before_error(750.0),
        ))
        .expect("the host equipment joins");
    let before = dwelling.ports.electrical_totals();

    let err = dwelling
        .step()
        .expect_err("the invalid output ends the run");

    assert!(matches!(err, HaresError::HostEquipment { .. }));
    let after = dwelling.ports.electrical_totals();
    assert_eq!(after.load_power_w, before.load_power_w);
    assert_eq!(after.generation_power_w, before.generation_power_w);
    assert_eq!(after.reactive_power_var, before.reactive_power_var);
    assert_eq!(
        dwelling.health().port_rollbacks,
        1,
        "the invalid host contribution is rolled back and accounted for"
    );
}

/// A pending error recorded by the non-`Result` `reset_stochastic_state` hook
/// during warm-up restoration surfaces and ends the run.
#[test]
fn host_equipment_reset_stochastic_state_pending_error_ends_the_run() {
    let mut dwelling = synthetic_dwelling(4109, 172_800);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_reset_error("reset failed"),
        ))
        .expect("the host equipment joins");

    let warmup = hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..hares_input::WarmupConfig::default()
    };
    let err = dwelling
        .run_warmup_converged(&warmup)
        .expect_err("the reset failure surfaces after the replay");
    assert!(
        err.to_string().contains("reset failed"),
        "the warm-up restoration names the reset failure: {err}"
    );
    assert!(
        ended_message(&mut dwelling).contains("the run ended at an earlier step"),
        "the terminal error latches"
    );
}

/// A factory-created equipment reaches the same warm-up stochastic reset as
/// a directly added one, and its pending failure stops the build.
#[test]
fn factory_equipment_reset_failure_ends_warmup() {
    let warmup = hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..hares_input::WarmupConfig::default()
    };
    let mut builder =
        fixture_builder_with_options(Vec::new(), hares_input::Warmup::Converge(warmup));
    builder.add_custom_equipment_factory(Arc::new(|| {
        Ok(
            Box::new(HostEquipment::new("Host Boiler").with_reset_error("factory reset failed"))
                as Box<dyn Equipment>,
        )
    }));

    let err = match builder.build() {
        Ok(_) => panic!("the factory equipment's warm-up reset failure must end the build"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("factory reset failed"),
        "the warm-up failure preserves the factory equipment's cause: {err}"
    );
}

/// Under the observing build the observed dispatch pass propagates a host
/// equipment's control failure the same way the plain pass does.
#[cfg(feature = "observe")]
#[test]
fn host_equipment_control_failure_propagates_in_observed_dispatch() {
    let mut dwelling = synthetic_dwelling(4110, 3600);
    dwelling.enable_observer(8);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_apply_error("observed bad signal"),
        ))
        .expect("the host equipment joins");
    dwelling.apply_control(
        "Host Load",
        ControlSignal::PowerSetpoint {
            active_power_w: 1_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let err = dwelling
        .step()
        .expect_err("the observed host control failure ends the run");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "apply_control" && message == "observed bad signal"),
        "the observed dispatch propagates the host failure: {err:?}"
    );
}

/// A factory-created host equipment whose `init` fails ends the build with
/// its typed `HostEquipment` cause preserved, so the host binding can recover
/// the original exception rather than a flattened config error.
#[test]
fn factory_equipment_init_failure_preserves_cause_and_warnings() {
    let warning = tracing_capture::WarningCapture::new("host init warning");
    let _guard = warning.install();
    let mut builder = fixture_builder();
    builder.add_custom_equipment_factory(Arc::new(|| {
        Ok(
            Box::new(HostEquipment::new("Host Boiler").with_init_error("init exploded"))
                as Box<dyn Equipment>,
        )
    }));
    let blueprint = builder.freeze().expect("the blueprint freezes");
    let err = match blueprint.build() {
        Ok(_) => panic!("the host init failure must end the build"),
        Err(err) => err,
    };
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "init" && message == "init exploded"),
        "the build preserves the host init cause: {err:?}"
    );
    assert_eq!(
        warning.count(),
        1,
        "the failed factory equipment's init warning reaches the construction log"
    );
}

/// A host equipment that draws from a random stream receives a stable,
/// non-zero stream in its initialization config, so its stochastic draws are
/// reproducible.
#[test]
fn add_uninitialized_equipment_injects_a_random_stream_for_a_drawing_equipment() {
    let mut dwelling = synthetic_dwelling(4111, 600);
    let observation = Arc::new(Mutex::new(InitObservation::default()));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Stochastic")
                .using_rng_stream()
                .observing(Arc::clone(&observation)),
        ))
        .expect("the stochastic host equipment joins");

    let observed = observation.lock().expect("observation lock");
    let seed = observed
        .rng_seed_at_init
        .expect("the drawing equipment's init observed an injected stream");
    assert_ne!(
        seed, [0u8; 32],
        "the injected stream carries the dwelling key"
    );
}

/// A host equipment's display name can equal a built-in event load's distinct
/// system identity. Both factory and direct registration must reject the
/// resulting identical random stream instead of correlating the two models.
#[test]
fn host_equipment_rejects_a_stream_identity_already_in_use() {
    let mut builder = fixture_builder();
    builder.add_custom_equipment_factory(Arc::new(|| {
        Ok(Box::new(HostEquipment::new("ClothesWasher").using_rng_stream()) as Box<dyn Equipment>)
    }));
    let factory_err = match builder.build() {
        Ok(_) => panic!("the factory host shares the built-in washer's stream identity"),
        Err(err) => err,
    };
    assert!(
        factory_err.to_string().contains("same random stream"),
        "the factory rejection names the stream collision: {factory_err}"
    );

    let mut dwelling = fixture_builder().build().expect("the dwelling builds");
    let direct_err = dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("ClothesWasher").using_rng_stream(),
        ))
        .expect_err("the direct host shares the built-in washer's stream identity");
    assert!(
        direct_err.to_string().contains("same random stream"),
        "the direct rejection names the stream collision: {direct_err}"
    );
}

/// A host equipment whose name would collide with a reserved random-stream
/// identity is rejected before it joins, so it can never silently share the
/// schedule diversity's or scenario sampler's keystream.
#[test]
fn uninitialized_equipment_rejects_a_reserved_stream_identity() {
    let mut dwelling = synthetic_dwelling(4112, 600);
    let reserved = format!(
        "{}{}",
        hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX,
        "host"
    );
    let err = dwelling
        .add_uninitialized_equipment(Box::new(HostEquipment::new(&reserved).using_rng_stream()))
        .expect_err("a reserved stream identity is rejected");
    assert!(
        err.to_string().contains("reserved stream identity"),
        "the rejection names the reserved identity: {err}"
    );
}

/// A host equipment's `validate_signal` failure is nonterminal: the check
/// reports the failure without latching the run, so a later step still runs.
#[test]
fn host_equipment_validate_failure_is_nonterminal() {
    let mut dwelling = synthetic_dwelling(4113, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_validate_error("invalid state"),
        ))
        .expect("the host equipment joins");
    let signal = ControlSignal::PowerSetpoint {
        active_power_w: 1_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    };

    let err = dwelling
        .check_control("Host Load", &signal)
        .expect_err("the validation reports the host failure");
    assert!(
        matches!(&err, HaresError::HostEquipment { operation, message, .. }
            if operation == "validate_control" && message == "invalid state"),
        "the validation failure surfaces with its operation: {err:?}"
    );

    // The check is a pre-flight and does not queue or latch anything, so the
    // run still steps.
    dwelling
        .step()
        .expect("a nonterminal validation failure does not end the run");
}

/// `check_control` enforces the central numeric bounds before any
/// equipment's `validate_signal` runs, so an invalid payload is rejected at
/// the Phase-1 boundary rather than reaching a host or Python equipment
/// validator. The host is configured to fail validation, so the numeric-
/// bounds error winning proves the ordering.
#[test]
fn check_control_rejects_invalid_numeric_bounds_before_equipment_validation() {
    let mut dwelling = synthetic_dwelling(4115, 3600);
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Load").with_validate_error("invalid state"),
        ))
        .expect("the host equipment joins");
    let signal = ControlSignal::PowerSetpoint {
        active_power_w: f64::NAN,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    };

    let err = dwelling
        .check_control("Host Load", &signal)
        .expect_err("the numeric bounds reject the payload");
    assert!(
        matches!(&err, HaresError::Control(_)),
        "the numeric-bounds error must win over the equipment validator: {err:?}"
    );
}

/// A host equipment's step failure ends the equipment phase immediately: no
/// later equipment in the execution order steps.
#[test]
fn host_equipment_step_failure_skips_later_equipment() {
    let mut dwelling = synthetic_dwelling(4114, 3600);
    let later_calls = Arc::new(AtomicUsize::new(0));
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Failing").with_step_error("boom"),
        ))
        .expect("the failing host equipment joins");
    dwelling
        .add_uninitialized_equipment(Box::new(
            HostEquipment::new("Host Later").counting_steps(Arc::clone(&later_calls)),
        ))
        .expect("the later host equipment joins");

    let _ = dwelling.step().expect_err("the host failure ends the run");
    assert_eq!(
        later_calls.load(Ordering::SeqCst),
        0,
        "no later equipment steps after a host failure"
    );
}
