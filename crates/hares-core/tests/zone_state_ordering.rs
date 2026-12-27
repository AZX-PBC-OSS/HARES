//! Zone-state ordering within a step.
//!
//! Non-thermal (Independent-stage) equipment such as PV, batteries and EVs
//! steps before the envelope integrates, so it reads the zone temperatures
//! the previous step committed, the same predictor state thermal equipment
//! reads. The humidity solver's fallback to `env.zones` humidity is reachable
//! only before its own state exists; a multi-step run keeps its output valid.

use std::borrow::Cow;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hares_core::Dwelling;
use hares_equipment::{Equipment, EquipmentConfig};
use hares_types::{
    ControlCapabilities, CoreCapabilities, CoreOutput, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
    PortDeclaration, PortSlots, Telemetry,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn write_minimal_toml(path: &Path) {
    let content = r#"building_id = 4545

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#;
    fs::write(path, content).expect("failed to write synthetic TOML");
}

fn build_dwelling(tag: &str) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(format!("{tag}.toml"));
    write_minimal_toml(&path);
    Dwelling::from_toml_config(&path).expect("synthetic TOML must load")
}

// ---------------------------------------------------------------------------
// ZoneTemperatureSnifferEquipment
//
// An Independent-stage (non-thermal) equipment stub that records the zone
// temperatures seen by `env.zones` at the moment `step()` is called.
// This lets us verify that non-thermal equipment sees pre-integrate zone
// temperatures (the same predictor-consistent state as thermal equipment),
// NOT post-integrate temperatures written by `apply_thermal_update_to_zones`.
// ---------------------------------------------------------------------------

/// Shared record of zone temperatures captured inside each `step()` call.
type ZoneTempRecord = Arc<Mutex<Vec<f64>>>;

struct ZoneTemperatureSniffer {
    descriptor: EquipmentDescriptor,
    core_output: CoreOutput,
    telemetry: Telemetry,
    /// Zone temperatures recorded at each step() call (one entry per step).
    recorded_temps: ZoneTempRecord,
}

impl ZoneTemperatureSniffer {
    fn new(name: &str, recorded_temps: ZoneTempRecord) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0x4501),
                name: name.to_string(),
                end_use: EndUse::PV,
                equipment_type: Cow::Borrowed("ZoneTemperatureSniffer"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: vec![],
                zone_type: None,
            },
            core_output: CoreOutput::default(),
            telemetry: Telemetry::with_capacity(0),
            recorded_temps,
        }
    }
}

impl Equipment for ZoneTemperatureSniffer {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }
    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }
    fn set_equipment_id(&mut self, id: EquipmentId) -> hares_equipment::Result<()> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }
    fn ports(&self) -> &[PortDeclaration] {
        &[]
    }
    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        Ok(())
    }
    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        OperatingMode::On
    }
    fn step(
        &mut self,
        env: &EnvironmentState,
        _dt: Duration,
        _ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        let mut record = self.recorded_temps.lock().unwrap();
        for zone in &env.zones {
            record.push(zone.temperature_c);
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
    fn apply_signal(&mut self, _signal: &hares_types::ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// In every step, Independent-stage equipment reads exactly the zone
/// temperatures the previous step committed (the dwelling's zone state
/// before the step), never the values the step's own envelope integration
/// produces. The run must move the zone temperature, or the comparison could
/// not tell the two apart.
#[test]
fn nonthermal_equipment_reads_the_previous_steps_zone_temperatures() {
    let recorded: ZoneTempRecord = Arc::new(Mutex::new(Vec::new()));
    let mut dwelling = build_dwelling("zone-state-prior-step");
    dwelling
        .add_equipment(Box::new(ZoneTemperatureSniffer::new(
            "zone_temp_sniffer",
            Arc::clone(&recorded),
        )))
        .expect("add_equipment must succeed");

    let zone_temps = |dwelling: &Dwelling| -> Vec<f64> {
        dwelling
            .latest_env()
            .zones
            .iter()
            .map(|zone| zone.temperature_c)
            .collect()
    };

    let mut zone_state_moved = false;
    for step in 0..5 {
        let before = zone_temps(&dwelling);
        let seen_from = recorded.lock().unwrap().len();
        dwelling.step().expect("step must succeed");
        let seen = recorded.lock().unwrap()[seen_from..].to_vec();
        let after = zone_temps(&dwelling);

        assert_eq!(
            seen, before,
            "step {step}: equipment must see the zone temperatures committed before the step"
        );
        zone_state_moved |= after != before;
    }
    assert!(
        zone_state_moved,
        "the zone temperature never changed, so the run cannot distinguish \
         prior-step from integrated values"
    );
}

/// Defect 2 (mitigated): The humidity solver w_old fallback at
/// humidity_solver.rs:129-133 reads `zone.humidity_ratio` from `env.zones` only
/// when `self.humidity_ratios` lacks an entry for the zone. Because
/// `HumiditySolver::new` populates `humidity_ratios` for every zone in
/// `env.zones`, the fallback cannot be reached in steady-state operation.
///
/// This test verifies that a multi-step simulation completes without panic or
/// NaN in the humidity output — if the fallback were producing stale values
/// that broke the solver, this would surface as NaN or an extreme humidity ratio.
#[test]
fn humidity_solver_produces_valid_output_across_multiple_steps() {
    let mut dwelling = build_dwelling("zone-state-defect2");

    // Run 10 timesteps — enough to pass through any initialization edge case.
    for step in 0..10 {
        dwelling
            .step()
            .unwrap_or_else(|e| panic!("step {step} failed: {e}"));
    }

    // If the humidity fallback were broken (stale w_old) the solver would
    // produce NaN or a negative humidity ratio. Verify via the latest_env zones.
    let env = dwelling.latest_env();
    for zone in &env.zones {
        assert!(
            zone.humidity_ratio.is_finite() && zone.humidity_ratio >= 0.0,
            "zone {} humidity ratio must be finite and non-negative after 10 steps; got {}",
            zone.id.0,
            zone.humidity_ratio
        );
    }
}

/// A multi-zone synthetic TOML with the declared zone order and per-zone
/// setpoints. The conditioned zones start at distinct setpoints (cooling mode
/// at 22 C outdoor), the floating indoor zone starts at outdoor temperature,
/// and the foundation starts at ground temperature.
fn write_multi_zone_initialization_toml(path: &Path, reverse_zones: bool, deadband_c: f64) {
    let living = r#"[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 18.0
cooling_setpoint_c = 21.0
"#;
    let bedroom = r#"[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
display_name = "Bedroom"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 24.0
cooling_setpoint_c = 27.0
"#;
    let sunroom = r#"[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 8.0
volume_m3 = 21.6
"#;
    let attic = r#"[[zones]]
key = "attic"
kind = "attic"
conditioning = "conditioned"
display_name = "Attic"
floor_area_m2 = 10.0
volume_m3 = 27.0
heating_setpoint_c = 23.0
cooling_setpoint_c = 29.0
"#;
    let zones = if reverse_zones {
        [attic, sunroom, bedroom, living].join("\n")
    } else {
        [living, bedroom, sunroom, attic].join("\n")
    };
    let content = format!(
        r#"schema_version = 1

{zones}

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.75

[[occupancy]]
zone_key = "bedroom"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 7200
output_chunk_size = 64
master_seed = 7
setpoint_deadband_c = {deadband_c}
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 58.0
zone_volume_m3 = 156.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 26.0

[weather]
outdoor_temp_c = 22.0
dew_point_c = 8.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#
    );
    fs::write(path, content).expect("write multi-zone TOML");
}

#[test]
fn multi_zone_initial_temperatures_follow_zone_setpoints_and_conditioning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multi_zone.toml");
    write_multi_zone_initialization_toml(&path, false, 0.0);
    let dwelling = Dwelling::from_toml_config(&path).expect("multi-zone dwelling builds");
    let env = dwelling.latest_env();
    let temp_of = |id: u16| -> f64 {
        env.zones
            .iter()
            .find(|zone| zone.id.0 == id)
            .unwrap_or_else(|| panic!("zone {id} in environment"))
            .temperature_c
    };
    // Sorted canonical zone order: bedroom (id 1), living (id 2), sunroom
    // (id 3).
    assert_eq!(env.zones.len(), 4);
    assert_eq!(
        temp_of(1),
        27.0,
        "bedroom starts at its own 27 C cooling setpoint"
    );
    assert_eq!(
        temp_of(2),
        21.0,
        "living starts at its own 21 C cooling setpoint"
    );
    assert_eq!(
        temp_of(3),
        22.0,
        "floating sunroom starts at outdoor temperature"
    );
    assert_eq!(
        temp_of(4),
        29.0,
        "conditioned attic starts at its own 29 C cooling setpoint"
    );
}

#[test]
fn multi_zone_initialization_is_identical_across_canonicalized_zone_orders() {
    let first_dir = tempfile::tempdir().expect("tempdir");
    let second_dir = tempfile::tempdir().expect("tempdir");
    let first_path = first_dir.path().join("ordered.toml");
    let second_path = second_dir.path().join("reversed.toml");
    write_multi_zone_initialization_toml(&first_path, false, 1.0);
    write_multi_zone_initialization_toml(&second_path, true, 1.0);
    let first = Dwelling::from_toml_config(&first_path).expect("first builds");
    let second = Dwelling::from_toml_config(&second_path).expect("second builds");
    let first_temps: Vec<(u16, u64)> = first
        .latest_env()
        .zones
        .iter()
        .map(|zone| (zone.id.0, zone.temperature_c.to_bits()))
        .collect();
    let second_temps: Vec<(u16, u64)> = second
        .latest_env()
        .zones
        .iter()
        .map(|zone| (zone.id.0, zone.temperature_c.to_bits()))
        .collect();
    assert_eq!(
        first_temps, second_temps,
        "equivalent canonicalized zone declarations must initialize identically"
    );
}
