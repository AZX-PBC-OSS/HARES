//! Fluid-loop declarations come from the equipment's own fluid ports.
//!
//! The fluid solver's loop-type map is rebuilt from the instantiated
//! equipment's `ports()` fluid declarations at assembly and again whenever
//! the equipment list changes before the first step. This pins the loops the
//! former spec-name extraction missed: the shared DHW demand loop (declared
//! by water heaters, tankless units and wet appliances, never named in any
//! spec), and loops declared only by equipment added at runtime.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_equipment::{
    DHW_DEMAND_LOOP, ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig,
    EquipmentRegistry,
};
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse, EquipmentDescriptor,
    EquipmentId, ExecutionStage, FluidNodeId, FluidType, FuelType, HaresError,
    HeatTransferDirection, LoopId, OperatingMode, PortContribution, PortDeclaration, PortSlots,
    Telemetry,
};
use serde_json::json;

mod common;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// ResStock bldg0000007 fixture directory.
fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000007")
}

fn sim_config(duration: Duration) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: FixedOffset::west_opt(10 * 3600)
            .expect("UTC-10 offset is valid")
            .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
            .unwrap(),
        duration,
        time_res: Duration::seconds(900),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

fn dwelling_config(
    hpxml_path: PathBuf,
    schedule_path: PathBuf,
    weather_path: PathBuf,
    sim: SimulationConfig,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, None, 100, None),
        zone_manifest: None,
    }
}

fn resstock_bldg0000007_config(sim: SimulationConfig) -> DwellingConfig {
    dwelling_config(
        fixture_dir().join("home.xml"),
        fixture_dir().join("in.schedules.csv"),
        project_root().join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"),
        sim,
    )
}

/// The OCHRE `base-dhw-multiple.xml` sample: a tankless unit, the indirect
/// tank and a boiler, on the BEopt example schedule and the Denver weather
/// file.
fn ochre_base_dhw_multiple_config(sim: SimulationConfig) -> DwellingConfig {
    dwelling_config(
        project_root().join("tests/fixtures/hpxml/ochre_samples/base-dhw-multiple.xml"),
        project_root().join("data/examples/BEopt_example_schedule.csv"),
        project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        sim,
    )
}

/// Typed config for the probe water heater the runtime-add test registers.
fn probe_wh_config() -> ElectricResistanceWaterHeaterConfig {
    ElectricResistanceWaterHeaterConfig {
        equipment_id: None,
        zone_id: Some(1),
        loop_id: Some(7),
        tank_volume_m3: None,
        tank_height_m: None,
        energy_factor: None,
        uniform_energy_factor: None,
        heating_capacity_w: Some(4_500.0),
        ua_w_per_k: None,
        setpoint_c: Some(52.0),
        deadband_c: None,
        max_tank_temp_c: None,
        initial_tank_temp_c: None,
        tank_nodes: None,
        avg_water_draw_l_per_day: None,
        draw_flow_rate_kg_s: None,
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        performance_adjustment: None,
        zone_type: None,
        first_hour_rating_m3: None,
        element_power_w: None,
        max_setpoint_ramp_rate_c_per_min: None,
        element_priority_mode: None,
        jacket_r_value_m2_k_w: None,
        max_combined_power_w: None,
        fixture_delivery_temp_c: None,
        hot_draw_temp_c: None,
        branch_circuit: None,
    }
}

fn built_probe_wh(env: &hares_types::EnvironmentState) -> Box<dyn Equipment> {
    let cfg = EquipmentConfig::from_typed(
        "Probe WH".to_string(),
        "Resistance Water Heater".to_string(),
        probe_wh_config(),
    )
    .expect("typed water-heater config");
    let registry = EquipmentRegistry::new();
    let mut heater = registry
        .create("Electric Resistance Water Heater", cfg.clone())
        .expect("registry must create the water heater");
    heater
        .init(&cfg, env)
        .expect("water heater inits against the dwelling's environment");
    heater
}

/// The fluid solver's loop-type map mirrors the dwelling's own fluid port
/// declarations: every loop an accumulator carries is declared, with the
/// type its declaring ports agree on. Over two inputs (the ResStock fixture's
/// storage water heater and wet appliances, and the OCHRE sample's tankless,
/// indirect tank and boiler) the map equals the union of the equipment's
/// declarations and the DHW demand loop is Water.
#[test]
fn fluid_loops_come_from_port_declarations() {
    for (label, config) in [
        (
            "resstock bldg0000007",
            resstock_bldg0000007_config(sim_config(Duration::hours(1))),
        ),
        (
            "ochre base-dhw-multiple",
            ochre_base_dhw_multiple_config(sim_config(Duration::hours(1))),
        ),
    ] {
        let dwelling = Dwelling::from_config(config)
            .unwrap_or_else(|err| panic!("{label}: dwelling builds from fixture: {err}"));

        let declared = hares_types::ports::fluid_loop_declarations(
            &dwelling
                .equipment()
                .iter()
                .flat_map(|eq| eq.ports().iter().copied())
                .collect::<Vec<_>>(),
        );
        assert!(
            declared.contains(&(DHW_DEMAND_LOOP, FluidType::Water)),
            "{label}: the DHW demand loop must be declared Water by the \
             fixture's equipment ports; declared: {declared:?}"
        );

        for acc in &dwelling.ports.fluid {
            assert_eq!(
                dwelling.fluid_solver.loop_fluid_type(acc.loop_id),
                Some(acc.fluid_type),
                "{label}: accumulator loop {:?} must be declared in the solver's \
                 map with the accumulator's fluid type",
                acc.loop_id
            );
        }
    }
}

/// Equipment added at runtime declares its loops through the same refresh
/// that rebuilds the port-slot table: the fluid solver's map gains the
/// added equipment's loop before the first step, and loses it when the
/// equipment leaves. Stepping with the runtime-added loop must not fail
/// as an undeclared loop.
#[test]
fn runtime_added_equipment_declares_its_loops() {
    let config = resstock_bldg0000007_config(sim_config(Duration::hours(1)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");

    dwelling
        .add_equipment(built_probe_wh(dwelling.latest_env()))
        .expect("runtime add before the first step");

    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
        Some(FluidType::Water),
        "the runtime-added water heater's loop must be declared from its port"
    );

    dwelling
        .remove_equipment("Probe WH")
        .expect("runtime remove while no step has run");
    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
        None,
        "the loop-type map comes from the live equipment's own fluid \
         declarations alone: once its only declarer leaves, the loop is \
         undeclared, freeing its fluid type for the next declarer"
    );

    // Re-add and step: the declared loop must survive into the run, and the
    // step must not fail the loop as undeclared. After the first step the
    // map and port-slot table extend monotonically with later roster changes.
    dwelling
        .add_equipment(built_probe_wh(dwelling.latest_env()))
        .expect("re-add before the first step");
    dwelling
        .step()
        .expect("a step with the runtime-added loop must not fail as undeclared");
}

/// A water heater declaring `Glycol` on the DHW demand loop, which the
/// fixture's water heater and wet appliances declare `Water`, is the
/// conflicting-type construction error: two ports declaring one loop with
/// different fluid types never build.
#[test]
fn conflicting_port_fluid_types_are_a_construction_error() {
    let config = resstock_bldg0000007_config(sim_config(Duration::hours(1)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");

    dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Glycol Probe".to_string(),
            DHW_DEMAND_LOOP,
            FluidType::Glycol,
            0.0,
        )))
        .expect_err(
            "adding a Glycol port on the Water-declared DHW demand loop must \
             fail the construction",
        );
}

/// A flow-carrying equipment added after the first step extends the live
/// fluid loop table and solver monotonically: the new loop's accumulator is
/// appended without disturbing the existing layout, its loop type installs
/// beside the surviving loops, and the surviving loop's last-known
/// temperatures survive the install bit-for-bit. The next step resolves both
/// loops without failing as undeclared.
#[test]
fn post_step_fluid_loop_extension_preserves_surviving_loop_temperatures() {
    let config = resstock_bldg0000007_config(sim_config(Duration::hours(1)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");
    dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Primary Loop Flow".to_string(),
            LoopId(7),
            FluidType::Water,
            0.2,
        )))
        .expect("the primary loop equipment joins before the first step");
    dwelling
        .step()
        .expect("the primary loop flows on the first step");

    let payload_before = dwelling.fluid_solver.snapshot_payload();
    assert!(
        payload_before
            .as_chunks::<3>()
            .0
            .iter()
            .any(|chunk| chunk[0] == f64::from(7_u16)),
        "the first step must record loop 7's last-known temperatures, payload={payload_before:?}"
    );
    let existing_fluid: Vec<_> = dwelling
        .ports
        .fluid
        .iter()
        .map(|acc| (acc.loop_id, acc.fluid_type, acc.node_id))
        .collect();

    dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Secondary Loop Flow".to_string(),
            LoopId(8),
            FluidType::Glycol,
            0.3,
        )))
        .expect("a post-step new non-conflicting fluid loop extends the live table");

    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
        Some(FluidType::Water),
        "the surviving loop keeps its declared type"
    );
    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(8)),
        Some(FluidType::Glycol),
        "the new loop's type is merged into the solver's map"
    );
    assert_eq!(
        dwelling.fluid_solver.snapshot_payload(),
        payload_before,
        "installing the extended loop-type map preserves surviving last-known temperatures"
    );
    let extended_fluid: Vec<_> = dwelling
        .ports
        .fluid
        .iter()
        .map(|acc| (acc.loop_id, acc.fluid_type, acc.node_id))
        .collect();
    assert_eq!(
        extended_fluid[..existing_fluid.len()],
        existing_fluid[..],
        "existing fluid accumulators keep their order"
    );
    assert_eq!(
        extended_fluid.last().copied(),
        Some((LoopId(8), FluidType::Glycol, FluidNodeId(0))),
        "exactly the new loop accumulator is appended"
    );

    dwelling
        .step()
        .expect("both the surviving and newly added loops resolve on the next step");
    let loop_8 = dwelling
        .fluid_solver
        .loop_state(LoopId(8))
        .expect("the new loop carries state after the step");
    assert_eq!(loop_8.fluid_type, FluidType::Glycol);
    let payload_after = dwelling.fluid_solver.snapshot_payload();
    for loop_id in [7_u16, 8] {
        assert!(
            payload_after
                .as_chunks::<3>()
                .0
                .iter()
                .any(|chunk| chunk[0] == f64::from(loop_id)),
            "loop {loop_id}'s temperatures are recorded after the step, payload={payload_after:?}"
        );
    }
}

/// Replacing a loop's only declarer after step 0 keeps the evicted loop's
/// accumulator and temperature history while appending the replacement's new
/// loop. Both loops remain resolvable on the following step.
#[test]
fn post_step_replacement_extends_fluid_loops_without_dropping_evicted_loop() {
    let config = resstock_bldg0000007_config(sim_config(Duration::hours(1)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");
    dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Primary Loop Flow".to_string(),
            LoopId(7),
            FluidType::Water,
            0.2,
        )))
        .expect("the primary loop equipment joins before the first step");
    dwelling.step().expect("the primary loop flows");
    let payload_before = dwelling.fluid_solver.snapshot_payload();
    assert!(!payload_before.is_empty());

    dwelling
        .replace_equipment(
            "Primary Loop Flow",
            Box::new(FluidLoopEquipment::new(
                "Replacement Loop Flow".to_string(),
                LoopId(8),
                FluidType::Glycol,
                0.3,
            )),
        )
        .expect("the replacement's new loop extends the live layout");

    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
        Some(FluidType::Water),
        "the evicted equipment's loop remains declared monotonically"
    );
    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(8)),
        Some(FluidType::Glycol)
    );
    assert_eq!(
        dwelling.fluid_solver.snapshot_payload(),
        payload_before,
        "the evicted loop's last-known temperatures survive replacement"
    );
    assert!(
        dwelling
            .ports
            .fluid
            .iter()
            .any(|acc| acc.loop_id == LoopId(7))
            && dwelling
                .ports
                .fluid
                .iter()
                .any(|acc| acc.loop_id == LoopId(8))
    );

    dwelling
        .step()
        .expect("both loops resolve after replacement");
    let payload_after = dwelling.fluid_solver.snapshot_payload();
    for loop_id in [7_u16, 8] {
        assert!(
            payload_after
                .as_chunks::<3>()
                .0
                .iter()
                .any(|chunk| chunk[0] == f64::from(loop_id)),
            "loop {loop_id} retains or gains temperature history, payload={payload_after:?}"
        );
    }
}

/// A post-step candidate redeclaring an existing loop with another fluid type
/// fails closed and leaves the roster, port layout, solver loop map and
/// last-known temperatures untouched.
#[test]
fn post_step_conflicting_fluid_extension_leaves_state_untouched() {
    let config = resstock_bldg0000007_config(sim_config(Duration::hours(1)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");
    dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Primary Loop Flow".to_string(),
            LoopId(7),
            FluidType::Water,
            0.2,
        )))
        .expect("the primary loop equipment joins before the first step");
    dwelling
        .step()
        .expect("the primary loop flows on the first step");

    let names_before: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let fluid_before = dwelling.ports.fluid.clone();
    let payload_before = dwelling.fluid_solver.snapshot_payload();

    let err = dwelling
        .add_equipment(Box::new(FluidLoopEquipment::new(
            "Conflict Loop Flow".to_string(),
            LoopId(7),
            FluidType::Glycol,
            0.1,
        )))
        .expect_err("a conflicting fluid type on an existing loop must be rejected");
    let message = err.to_string();
    assert!(
        message.contains("Conflict Loop Flow")
            && message.contains("LoopId(7)")
            && message.contains("Water")
            && message.contains("Glycol"),
        "the rejection names the equipment, loop and both fluid types, got: {message}"
    );

    assert_eq!(
        dwelling
            .equipment()
            .iter()
            .map(|eq| eq.descriptor().name.clone())
            .collect::<Vec<_>>(),
        names_before,
        "the rejected equipment must not join the roster"
    );
    assert_eq!(
        dwelling.ports.fluid, fluid_before,
        "the rejected extension must not append or mutate fluid accumulators"
    );
    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
        Some(FluidType::Water),
        "the live loop type must be unchanged"
    );
    assert_eq!(
        dwelling.fluid_solver.snapshot_payload(),
        payload_before,
        "the surviving loop temperatures must be unchanged"
    );
}

/// A minimal equipment whose single fluid port declares one loop and, when
/// `flow_rate_kg_s > 0`, deposits a source contribution on it each step.
struct FluidLoopEquipment {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    flow_rate_kg_s: f64,
}

impl FluidLoopEquipment {
    fn new(name: String, loop_id: LoopId, fluid_type: FluidType, flow_rate_kg_s: f64) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0),
                name,
                end_use: EndUse::OTHER,
                equipment_type: std::borrow::Cow::Borrowed("FluidLoopEquipment"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: vec![],
                zone_type: None,
            },
            ports: vec![PortDeclaration::fluid(loop_id, fluid_type)],
            telemetry: Telemetry::with_capacity(1),
            core_output: CoreOutput::default(),
            flow_rate_kg_s,
        }
    }
}

impl Equipment for FluidLoopEquipment {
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

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &hares_types::EnvironmentState,
    ) -> Result<(), HaresError> {
        Ok(())
    }

    fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
        OperatingMode::Off
    }

    fn step(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _dt: std::time::Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        if self.flow_rate_kg_s > 0.0 {
            let decl = self.ports[0];
            ports.accumulate(&PortContribution::Fluid {
                loop_id: decl.loop_id.expect("fluid declaration carries a loop"),
                flow_rate_kg_s: self.flow_rate_kg_s,
                supply_temp_c: 60.0,
                return_temp_c: 50.0,
                fluid_type: decl.fluid_type.expect("fluid declaration carries a type"),
                thermal_power_w: None,
                node_id: decl.fluid_node_id.unwrap_or(FluidNodeId(0)),
                direction: HeatTransferDirection::Source,
            })?;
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
        Ok(vec![])
    }

    fn load_state(&mut self, _state: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn apply_signal(&mut self, _signal: &ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }
}

/// The live fluid loop declarations ordered by id, excluding the unassigned
/// sentinel and the reserved shared DHW demand loop.
fn live_supply_loop_ids(dwelling: &Dwelling) -> Vec<u16> {
    let mut ids: Vec<u16> = dwelling
        .fluid_solver
        .loop_types()
        .keys()
        .map(|id| id.0)
        .filter(|&id| id != 0 && id != DHW_DEMAND_LOOP.0)
        .collect();
    ids.sort_unstable();
    ids
}

fn added_supply_loop(dwelling: &Dwelling, name: &str) -> LoopId {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .ports()
        .iter()
        .filter(|p| p.port_type == hares_types::PortType::Fluid)
        .filter_map(|p| p.loop_id)
        .find(|id| *id != DHW_DEMAND_LOOP)
        .unwrap_or_else(|| panic!("'{name}' declares a supply fluid loop"))
}

#[test]
fn live_spec_loop_allocation_is_strictly_above_live_declarations() {
    let sim = sim_config(Duration::hours(2));
    let mut dwelling = Dwelling::from_config(ochre_base_dhw_multiple_config(sim))
        .expect("the multiple-DHW sample builds");
    let live_max_before = live_supply_loop_ids(&dwelling)
        .into_iter()
        .max()
        .unwrap_or(0);

    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Boiler", "Live Boiler"))
        .expect("a live boiler allocates a loop above the live declarations");
    let boiler_loop = added_supply_loop(&dwelling, "Live Boiler");
    let live_max_after_boiler = live_supply_loop_ids(&dwelling).into_iter().max().unwrap();
    assert!(
        boiler_loop.0 > live_max_before,
        "allocated loop {} must be strictly above the live max {live_max_before}",
        boiler_loop.0
    );
    assert_eq!(live_max_after_boiler, boiler_loop.0);

    dwelling
        .add_equipment_spec(common::live_matrix_spec("Gas Water Heater", "Live Gas WH"))
        .expect("a live water heater allocates the next loop above the live declarations");
    let wh_loop = added_supply_loop(&dwelling, "Live Gas WH");
    assert!(
        wh_loop.0 > live_max_after_boiler,
        "the second allocation {} must be strictly above the live max {live_max_after_boiler}",
        wh_loop.0
    );

    // An explicitly attached high loop id also raises the next allocation
    // above it: allocation is over live declarations, not the constructor
    // defaults.
    dwelling
        .add_equipment_spec(common::sample_equipment_spec(
            "Electric Boiler",
            "Explicit High Loop",
            json!({"fraction_load_served": 0.0, "loop_id": 40}),
        ))
        .expect("an explicit high loop id joins");
    assert_eq!(
        added_supply_loop(&dwelling, "Explicit High Loop"),
        LoopId(40)
    );
    dwelling
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Boiler",
            "Above High Loop",
        ))
        .expect("the next live boiler allocates above the explicit live loop");
    let above_high = added_supply_loop(&dwelling, "Above High Loop");
    assert!(
        above_high.0 > 40,
        "allocation {} must exceed the live explicit loop 40",
        above_high.0
    );
    dwelling.step().expect("the loop-extended dwelling steps");
}

#[test]
fn live_spec_conflicting_fluid_loop_is_rejected_atomically() {
    let sim = sim_config(Duration::hours(1));
    let mut dwelling = Dwelling::from_config(ochre_base_dhw_multiple_config(sim))
        .expect("the multiple-DHW sample builds");
    let live_loops = dwelling.fluid_solver.loop_types().clone();
    let existing_loop = live_supply_loop_ids(&dwelling)
        .into_iter()
        .next()
        .expect("the fixture declares a live supply fluid loop");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let spec = common::sample_equipment_spec(
        "Gas Boiler",
        "Conflicting Glycol Boiler",
        json!({
            "fraction_load_served": 0.0,
            "loop_id": existing_loop,
            "fluid_type": "Glycol"
        }),
    );
    let err = dwelling
        .add_equipment_spec(spec)
        .expect_err("a conflicting fluid type on a live loop must fail closed");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. }),
        "expected RejectedEquipment, got: {err:?}"
    );
    assert!(
        err.to_string().contains("conflicting fluid"),
        "the refusal names the fluid conflict: {err}"
    );
    assert_eq!(
        dwelling.fluid_solver.loop_types(),
        &live_loops,
        "the fluid loop-type map is untouched"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected add leaves the dwelling bitwise unchanged"
    );
}
