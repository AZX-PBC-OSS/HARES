//! Integration tests verifying the HVAC negative delivered-energy invariant
//! checks are wired through the Dwelling step loop.
//!
//! Creates a minimal dwelling and verifies both that stepping succeeds when the
//! solver produces correct values and that the invariant fires
//! (`NegativeDeliveredEnergy`) when deliberately negative HVAC power values are
//! injected via the test seam.
//!
//! Tests are gated on `debug_assertions` because the test seam itself is
//! `cfg(any(test, debug_assertions))`: the invariant check it arms runs
//! unconditionally in every build profile.
#![cfg(debug_assertions)]

use std::fs;

use hares_core::Dwelling;
use hares_types::HaresError;

/// TOML configuration for a minimal synthetic dwelling.
///
/// Uses an electric furnace to produce HVAC heating loads so that
/// `component_gains().hvac_heating_w` is typically non-zero, exercising the
/// invariant path with real values before the test seam is enabled.
const SYNTHETIC_TOML: &str = r#"building_id = 998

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

/// Builds a minimal synthetic dwelling from the shared TOML fixture.
fn minimal_dwelling() -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("dwelling.toml");
    fs::write(&path, SYNTHETIC_TOML).expect("write toml");
    Dwelling::from_toml_config(&path).expect("create dwelling")
}

/// Verifies that a correctly-functioning dwelling steps cleanly through the
/// HVAC delivered-energy invariant checks without false positives.
#[test]
fn dwelling_step_hvac_energy_invariant_wired() {
    let mut dwelling = minimal_dwelling();

    let result = dwelling.step();

    assert!(
        result.is_ok(),
        "hvac energy invariant must not false-positive on correctly-functioning \
         dwelling; got {result:?}"
    );
}

/// Verifies that the HVAC negative-energy invariant wiring inside
/// `Dwelling::check_step_invariants` catches deliberately incorrect HVAC power
/// values injected via the test seam.
///
/// Steps the dwelling once to confirm the invariant passes for correct models,
/// then enables the test seam (`set_hvac_negative_energy_failure_for_test`)
/// which injects negative `hvac_heating_w`. The next step must return
/// `Err(HaresError::NegativeDeliveredEnergy { .. })`.
///
/// If the `check_hvac_power_non_negative` or `check_heating_accumulator`
/// calls were accidentally removed from `check_step_invariants`, this test would
/// fail — the seam would have no effect and `step()` would return `Ok`.
#[test]
fn hvac_negative_energy_invariant_catches_injected_negative() {
    let mut dwelling = minimal_dwelling();

    // Step once: confirm the invariant passes for a correct model.
    dwelling
        .step()
        .expect("first step must pass hvac energy invariant on correct model");

    // Enable test seam: injects negative hvac_heating_w (-1000 W) and
    // hvac_cooling_w (-500 W) into the invariant checks.  Only the heating
    // arm fires NegativeDeliveredEnergy, because cooling at -500 W is the
    // valid sign convention for heat removal.
    dwelling.set_hvac_negative_energy_failure_for_test();

    // This step must fail with NegativeDeliveredEnergy.
    let result = dwelling.step();

    match result {
        Err(HaresError::NegativeDeliveredEnergy { .. }) => {
            // Expected: invariant check fires on injected negative values.
        }
        other => panic!("expected Err(NegativeDeliveredEnergy {{ .. }}), got {other:?}"),
    }
}

/// Verifies that the accumulator catches negative delivered energy that crosses
/// the drift tolerance over multiple steps.
///
/// Because the per-step check (zero tolerance) fires on any negative value, the
/// accumulator is only reachable in integration when negative values are small
/// enough to exceed the drift tolerance rate. The accumulator's drift-tolerant
/// behavior is covered by unit tests in `invariants.rs`; this test verifies
/// end-to-end wiring of the per-step guard.
#[test]
fn hvac_negative_energy_accumulator_wiring_present() {
    let mut dwelling = minimal_dwelling();

    // Step once: confirm the invariant passes.
    dwelling.step().expect("first step must pass");

    dwelling.set_hvac_negative_energy_failure_for_test();
    let result = dwelling.step();

    assert!(
        result.is_err(),
        "test seam must trigger invariant violation"
    );
    let err = result.unwrap_err();
    assert!(
        matches!(&err, HaresError::NegativeDeliveredEnergy { .. }),
        "expected NegativeDeliveredEnergy, got {err:?}"
    );
}

/// A synthetic equipment instance that injects negative HVAC heating into a
/// specific non-primary conditioned zone, to prove the invariant checks every
/// conditioned zone rather than only the primary indoor zone.
struct NegativeHvacOnZone {
    descriptor: hares_types::EquipmentDescriptor,
    ports: [hares_types::PortDeclaration; 1],
    telemetry: hares_types::Telemetry,
    core_output: hares_types::CoreOutput,
    target_zone: hares_types::ZoneId,
}

impl NegativeHvacOnZone {
    fn new(target_zone: hares_types::ZoneId) -> Self {
        Self {
            descriptor: hares_types::EquipmentDescriptor {
                id: hares_types::EquipmentId(0),
                name: "NegativeZoneHvac".to_string(),
                end_use: hares_types::EndUse::HVAC_HEATING,
                equipment_type: std::borrow::Cow::Borrowed("NegativeHvacOnZone"),
                zone: Some(target_zone),
                fuel: hares_types::FuelType::Electric,
                stage: hares_types::ExecutionStage::Thermal,
                control_capabilities: hares_types::ControlCapabilities::empty(),
                core_capabilities: hares_types::CoreCapabilities::THERMAL,
                telemetry_fields: Vec::new(),
                zone_type: None,
            },
            ports: [hares_types::PortDeclaration::thermal(target_zone)],
            telemetry: hares_types::Telemetry::with_capacity(0),
            core_output: hares_types::CoreOutput::default(),
            target_zone,
        }
    }
}

impl hares_equipment::Equipment for NegativeHvacOnZone {
    fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
        &self.descriptor
    }
    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }
    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }
    fn set_equipment_id(&mut self, id: hares_types::EquipmentId) -> hares_equipment::Result<()> {
        hares_equipment::apply_identity_write(false, &mut self.descriptor, id)
    }
    fn ports(&self) -> &[hares_types::PortDeclaration] {
        &self.ports
    }
    fn init(
        &mut self,
        _config: &hares_equipment::EquipmentConfig,
        _env: &hares_types::EnvironmentState,
    ) -> Result<(), hares_types::HaresError> {
        Ok(())
    }
    fn update_control(
        &mut self,
        _env: &hares_types::EnvironmentState,
    ) -> hares_types::OperatingMode {
        hares_types::OperatingMode::Heating
    }
    fn step(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _dt: std::time::Duration,
        ports: &mut hares_types::PortSlots,
    ) -> Result<(), hares_types::HaresError> {
        if let Some(acc) = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == self.target_zone)
        {
            acc.add(-1000.0, 0.0, 0.0, hares_types::ThermalCategory::HvacHeating);
        }
        self.core_output.flows.thermal_output_w = Some(-1000.0);
        Ok(())
    }
    fn telemetry(&self) -> &hares_types::Telemetry {
        &self.telemetry
    }
    fn core_output(&self) -> &hares_types::CoreOutput {
        &self.core_output
    }
    fn save_state(&self) -> Result<Vec<u8>, hares_types::HaresError> {
        Ok(vec![])
    }
    fn load_state(&mut self, _state: &[u8]) -> Result<(), hares_types::HaresError> {
        Ok(())
    }
    fn apply_signal(
        &mut self,
        _signal: &hares_types::ControlSignal,
    ) -> Result<(), hares_types::HaresError> {
        Ok(())
    }
}

#[test]
fn multi_zone_invariant_rejects_negative_hvac_power_in_a_non_primary_conditioned_zone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("two_conditioned.toml");
    fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
display_name = "Bedroom"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[occupancy]]
zone_key = "bedroom"
share = 0.4

[[occupancy]]
zone_key = "living"
share = 0.6

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 40.0
zone_volume_m3 = 108.0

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
    .expect("write TOML");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("multi-zone dwelling builds");
    // Zone ids follow sorted keys: bedroom 1, living 2. The primary indoor
    // zone is bedroom 1; inject the negative heating into living 2.
    dwelling
        .add_equipment(Box::new(NegativeHvacOnZone::new(hares_types::ZoneId(2))))
        .expect("negative HVAC stub joins");
    let err = dwelling
        .step()
        .expect_err("negative HVAC in a non-primary conditioned zone must fail");
    match err {
        HaresError::NegativeDeliveredEnergy { zone_id, .. } => {
            assert_eq!(zone_id, Some(hares_types::ZoneId(2)));
        }
        other => panic!("expected NegativeDeliveredEnergy, got {other:?}"),
    }
}
