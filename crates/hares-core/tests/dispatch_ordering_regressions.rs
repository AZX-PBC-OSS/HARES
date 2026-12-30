//! Regression tests for control-state timing inside a single timestep:
//! dispatch ordering, telemetry staging, and the once-per-step HVAC control
//! commits that the Step 1c preparation / Step 2a commit split must preserve.
//!
//! The dispatch-ordering scenarios are deterministic: no stochastic
//! schedules, no RNG, no wall-clock or weather sampling of real files. They
//! build a minimal synthetic-TOML dwelling and inject a programmatic
//! `StubPowerEquipment` that is fully controllable via the same
//! `ControlSignal` / `DispatchRequest` boundary the production PV/Battery/EV
//! equipment uses.
//!
//! The HVAC control-state scenarios drive a real assembled `Dwelling` from a
//! spliced HPXML document over a constant-temperature synthetic EPW, so the
//! equipment's own thermostat, ER lockout clocks, and speed staging run
//! through the production pipeline exactly once per step.

use std::borrow::Cow;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::actor::Actor;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::{Equipment, EquipmentConfig};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::{
    BusId, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, Telemetry, TelemetryField, telemetry_keys as tk,
};

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

// ---------------------------------------------------------------------------
// Synthetic dwelling setup
// ---------------------------------------------------------------------------

/// Write a minimal synthetic-TOML dwelling that loads deterministically.
fn write_minimal_toml(path: &Path) {
    let content = r#"building_id = 4242

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
warmup = "disabled"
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
// StubPowerEquipment
//
// A non-thermal, electric-generating Equipment analogous to PV/Battery/EV:
//   - Stage: Independent (runs in the non-thermal equipment phase)
//   - Generates a fixed -base_kw signed electric power (negative = source)
//   - Supports CurtailmentPercent to scale that output 0..100%
//   - Writes a telemetry key "ac_power_kw" each step so we can observe
//     that equipment_telemetry is populated
//   - Records the last curtailment seen when step() ran, so tests can
//     assert that the dispatch reached us BEFORE the step for this timestep
// ---------------------------------------------------------------------------

struct StubPowerEquipment {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    base_kw: f64,
    /// Curtailment currently applied. 0.0 = no curtailment, 1.0 = 100%.
    curtailment_fraction: f64,
    /// The curtailment fraction that was in effect at the moment step() ran
    /// this timestep. This lets tests distinguish "dispatched and stepped
    /// same-timestep" from "dispatched but stepped pre-dispatch".
    curtailment_at_step_time: f64,
}

impl StubPowerEquipment {
    fn new(name: &str, base_kw: f64) -> Self {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(0x7001),
            name: name.to_string(),
            end_use: EndUse::PV,
            equipment_type: Cow::Borrowed("StubPowerEquipment"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::CURTAILMENT_PERCENT,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: vec![TelemetryField::power_kw(tk::AC_POWER_KW, "stub AC output")],
            zone_type: None,
        };
        let mut telemetry = Telemetry::with_capacity(1);
        telemetry.insert(tk::AC_POWER_KW, 0.0);
        Self {
            descriptor,
            telemetry,
            core_output: CoreOutput::default(),
            base_kw,
            curtailment_fraction: 0.0,
            curtailment_at_step_time: f64::NAN,
        }
    }
}

impl Equipment for StubPowerEquipment {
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
        _env: &EnvironmentState,
        _dt: Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        self.curtailment_at_step_time = self.curtailment_fraction;
        let effective_kw = self.base_kw * (1.0 - self.curtailment_fraction);
        // Deposit the generation on the electrical bus so the CoreOutput
        // below stays consistent with the port contribution (enforced by
        // validate_port_core_electrical_consistency in debug builds).
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: -effective_kw.max(0.0) * 1000.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })?;
        // Generation convention: signed_w will be negative for this source.
        self.core_output = CoreOutput {
            state: CoreState::default(),
            flows: CoreFlows {
                electric_w: Some(
                    ElectricPower::generation(effective_kw.max(0.0) * 1000.0)
                        .expect("effective_kw must be finite and non-negative"),
                ),
                ..Default::default()
            },
            performance: CorePerformance::default(),
        };
        self.telemetry.insert(tk::AC_POWER_KW, effective_kw);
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

    fn apply_signal(&mut self, signal: &ControlSignal) -> Result<(), HaresError> {
        if let ControlSignal::CurtailmentPercent { percent } = signal {
            self.curtailment_fraction = (percent / 100.0).clamp(0.0, 1.0);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OneShotActor: deterministic actor that emits one DispatchRequest on a
// specified step index. No RNG, no schedules.
// ---------------------------------------------------------------------------

struct OneShotActor {
    name: String,
    step_counter: u64,
    fire_on_step: u64,
    request: Option<DispatchRequest>,
}

impl OneShotActor {
    fn new(name: &str, fire_on_step: u64, request: DispatchRequest) -> Self {
        Self {
            name: name.to_string(),
            step_counter: 0,
            fire_on_step,
            request: Some(request),
        }
    }
}

impl Actor for OneShotActor {
    fn name(&self) -> &str {
        &self.name
    }
    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        if self.step_counter == self.fire_on_step
            && let Some(req) = self.request.take()
        {
            out.push(req);
        }
        self.step_counter += 1;
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Magnitude of generation (positive) observed on the stub. Generation is
/// stored via `ElectricPower::Generation(effective_kw)` whose `signed_w()`
/// is negative; we flip sign to report a positive generation magnitude.
fn stub_output_w(dwelling: &Dwelling, name: &str) -> f64 {
    let signed = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .and_then(|eq| eq.core_output().flows.electric_w)
        .map(|p| p.signed_w())
        .expect("stub equipment must be present");
    -signed
}

fn stub_equipment_id(dwelling: &Dwelling, name: &str) -> EquipmentId {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .map(|eq| eq.descriptor().id)
        .expect("stub equipment must be present")
}

// ---------------------------------------------------------------------------
// Non-thermal equipment steps AFTER actor decide and dispatcher apply so a
// control signal emitted by an actor at step N takes effect in step N rather
// than being delayed until step N+1.
// ---------------------------------------------------------------------------

#[test]
fn actor_curtailment_applies_same_step_to_nonthermal_equipment() {
    let stub_name = "pv_stub_same_step";
    let base_kw = 5.0;
    let mut dwelling = build_dwelling("same_step_curtailment");
    dwelling
        .add_equipment(Box::new(StubPowerEquipment::new(stub_name, base_kw)))
        .expect("add_equipment must succeed");

    // Actor fires on step 0 (first simulated step). With the fix the stub's
    // step() sees the curtailment in the same timestep the actor emitted it.
    dwelling
        .add_actor(Box::new(OneShotActor::new(
            "pv_derate",
            0,
            DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(stub_name)),
                signal: ControlSignal::CurtailmentPercent { percent: 50.0 },
                priority: PriorityTier::UserOverride,
            },
        )))
        .unwrap();

    dwelling.step().expect("step must succeed");

    // With pre-fix ordering the stub would have stepped BEFORE the actor
    // dispatch and its output would be the full base_kw.
    let observed_w = stub_output_w(&dwelling, stub_name);
    assert!(
        (observed_w - base_kw * 0.5 * 1000.0).abs() < 1e-9,
        "CurtailmentPercent(50) emitted by actor on step 0 must reduce stub output to 50% same step: expected={:.4} kW observed={:.4} kW",
        base_kw * 0.5,
        observed_w / 1000.0
    );

    // Introspect the stub to confirm the dispatch was in effect at step() time,
    // not just applied after step().
    let stub_ref = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == stub_name)
        .expect("stub must exist");
    // Downcast via telemetry readback is sufficient: AC_POWER_KW is written
    // inside step() using the curtailment that was active there.
    let ac = stub_ref
        .telemetry()
        .get(tk::AC_POWER_KW)
        .expect("telemetry must be populated");
    assert!(
        (ac - base_kw * 0.5).abs() < 1e-9,
        "step-time telemetry must reflect the curtailment dispatched pre-step: expected={:.4} observed={:.4}",
        base_kw * 0.5,
        ac
    );
}

// ---------------------------------------------------------------------------
// `latest_env.equipment_core` snapshots each equipment's current-step
// post-step `CoreOutput` so downstream consumers see this step's value rather
// than the prior step's value.
// ---------------------------------------------------------------------------

#[test]
fn equipment_core_reflects_current_step_after_dispatch() {
    let stub_name = "pv_stub_env_core";
    let base_kw = 4.0;
    let mut dwelling = build_dwelling("current_step_core_snapshot");
    dwelling
        .add_equipment(Box::new(StubPowerEquipment::new(stub_name, base_kw)))
        .expect("add_equipment must succeed");

    // Step once at baseline.
    dwelling.step().expect("step1 ok");
    let baseline_core_w = stub_output_w(&dwelling, stub_name);
    assert!(
        (baseline_core_w - base_kw * 1000.0).abs() < 1e-9,
        "baseline step must see full base_kw output ({} W), got {baseline_core_w} W",
        base_kw * 1000.0
    );

    // Queue a dispatch before step 2; after step 2 both the equipment's own
    // core_output AND latest_env.equipment_core must show the derated value.
    dwelling.queue_dispatch(DispatchRequest {
        target: DispatchTarget::ByName(Arc::from(stub_name)),
        signal: ControlSignal::CurtailmentPercent { percent: 80.0 },
        priority: PriorityTier::UserOverride,
    });
    dwelling.step().expect("step2 ok");

    let post_core_w = stub_output_w(&dwelling, stub_name);
    let expected = base_kw * 0.2 * 1000.0;
    assert!(
        (post_core_w - expected).abs() < 1e-9,
        "post-dispatch equipment core must be derated to 20%: expected={expected:.4} observed={post_core_w:.4}"
    );

    // latest_env.equipment_core must mirror the equipment's core_output for
    // the same step (not lag by one step).
    let id = stub_equipment_id(&dwelling, stub_name);
    let env_core = dwelling
        .latest_env()
        .equipment_core
        .get(&id)
        .expect("latest_env.equipment_core must contain stub after step");
    let env_kw = env_core
        .flows
        .electric_w
        .map(|p| -p.signed_w())
        .expect("env core must carry electric_w");
    assert!(
        (env_kw - post_core_w).abs() < 1e-12,
        "latest_env.equipment_core must mirror the equipment's current-step CoreOutput: env={env_kw:.6} eq={post_core_w:.6}"
    );
}

// ---------------------------------------------------------------------------
// `latest_env.equipment_telemetry` is seeded for joining equipment and
// refreshed each step so downstream consumers (Python bindings, actors on the
// next step) can read per-equipment telemetry.
// ---------------------------------------------------------------------------

#[test]
fn equipment_telemetry_populated_for_every_equipment_after_step() {
    let stub_name = "pv_stub_telemetry";
    let base_kw = 3.0;
    let mut dwelling = build_dwelling("step_equipment_telemetry_snapshot");
    assert!(
        dwelling.latest_env().equipment_telemetry.is_empty(),
        "a dwelling with no equipment has no telemetry snapshot"
    );
    dwelling
        .add_equipment(Box::new(StubPowerEquipment::new(stub_name, base_kw)))
        .expect("add_equipment must succeed");

    // A joining unit's current telemetry is visible before the first step,
    // so an actor can observe its equipment when it joins the roster.
    let joining = dwelling
        .latest_env()
        .equipment_telemetry
        .get(stub_name)
        .expect("joining equipment telemetry must be seeded on add");
    assert_eq!(
        joining,
        dwelling.equipment()[0].telemetry(),
        "seeded telemetry must mirror the joining equipment"
    );

    dwelling.step().expect("step must succeed");

    let env = dwelling.latest_env();
    assert!(
        !env.equipment_telemetry.is_empty(),
        "equipment_telemetry must be populated after the first step"
    );
    for eq in dwelling.equipment() {
        let name = &eq.descriptor().name;
        let snapshot = env
            .equipment_telemetry
            .get(name)
            .unwrap_or_else(|| panic!("missing equipment_telemetry entry for '{name}'"));
        let live = eq.telemetry();
        assert_eq!(
            snapshot, live,
            "equipment_telemetry snapshot for '{name}' must mirror the equipment's live telemetry"
        );
    }
}

// ---------------------------------------------------------------------------
// Priority enforcement across dispatch passes in one step: a Safety signal
// arriving in the pre-thermal-FSM pass must NOT be overwritten by a lower-tier
// (Schedule) signal emitted by an actor later in the same step, and vice
// versa. The dispatcher carries a cross-pass seen-targets ledger.
// ---------------------------------------------------------------------------

#[test]
fn priority_inversion_safety_wins_over_later_low_priority_signal() {
    let stub_name = "pv_stub_priority";
    let base_kw = 6.0;

    // Scenario A: Safety queued externally (pre-dispatch), Schedule emitted
    // by actor (post-decide). Safety must win -> full curtailment observed.
    let mut dwelling_a = build_dwelling("priority_safety_pre_dispatch");
    dwelling_a
        .add_equipment(Box::new(StubPowerEquipment::new(stub_name, base_kw)))
        .expect("add_equipment must succeed");
    dwelling_a.queue_dispatch(DispatchRequest {
        target: DispatchTarget::ByName(Arc::from(stub_name)),
        signal: ControlSignal::CurtailmentPercent { percent: 100.0 },
        priority: PriorityTier::Safety,
    });
    dwelling_a
        .add_actor(Box::new(OneShotActor::new(
            "schedule_reenable",
            0,
            DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(stub_name)),
                signal: ControlSignal::CurtailmentPercent { percent: 0.0 },
                priority: PriorityTier::Schedule,
            },
        )))
        .unwrap();
    dwelling_a.step().expect("scenario A step must succeed");
    let observed_a = stub_output_w(&dwelling_a, stub_name);
    assert!(
        observed_a.abs() < 1e-9,
        "Scenario A: Safety queued pre-dispatch must beat later Schedule (observed {observed_a:.6} kW, expected ~0)"
    );

    // Scenario B: Schedule queued externally, Safety emitted by actor.
    // Safety must still win -> full curtailment.
    let mut dwelling_b = build_dwelling("priority_safety_actor_dispatch");
    dwelling_b
        .add_equipment(Box::new(StubPowerEquipment::new(stub_name, base_kw)))
        .expect("add_equipment must succeed");
    dwelling_b.queue_dispatch(DispatchRequest {
        target: DispatchTarget::ByName(Arc::from(stub_name)),
        signal: ControlSignal::CurtailmentPercent { percent: 0.0 },
        priority: PriorityTier::Schedule,
    });
    dwelling_b
        .add_actor(Box::new(OneShotActor::new(
            "safety_block",
            0,
            DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(stub_name)),
                signal: ControlSignal::CurtailmentPercent { percent: 100.0 },
                priority: PriorityTier::Safety,
            },
        )))
        .unwrap();
    dwelling_b.step().expect("scenario B step must succeed");
    let observed_b = stub_output_w(&dwelling_b, stub_name);
    assert!(
        observed_b.abs() < 1e-9,
        "Scenario B: Safety emitted by actor must beat earlier Schedule (observed {observed_b:.6} kW, expected ~0)"
    );
}

// ---------------------------------------------------------------------------
// HumiditySolver telemetry survives the step boundary.
//
// `apply_humidity_update_to_zones` writes the per-zone semi-implicit alpha
// under a synthetic "HumiditySolver" key. The roster and checkpoint snapshot
// filters exempt that key (it belongs to no equipment instance), so the alpha
// stays observable across steps.
// ---------------------------------------------------------------------------

#[test]
fn humidity_solver_telemetry_survives_the_step() {
    let mut dwelling = build_dwelling("humidity_solver_telemetry");

    dwelling.step().expect("step must succeed");

    let env = dwelling.latest_env();
    assert!(
        env.equipment_telemetry
            .contains_key(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY),
        "HumiditySolver entry must survive the equipment_telemetry retain after step"
    );

    let telem = env
        .equipment_telemetry
        .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
        .expect("HumiditySolver telemetry must be present");

    let alpha_key_prefix = hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA;
    let has_alpha_keys = telem.keys().any(|k| k.starts_with(alpha_key_prefix));
    assert!(
        has_alpha_keys,
        "HumiditySolver telemetry must contain per-zone alpha keys (prefix: {alpha_key_prefix})"
    );
}

// ---------------------------------------------------------------------------
// Assembled HVAC control-state timing inside a real `Dwelling`.
//
// The Step 1c preparation / Step 2a commit split must advance the ER hard and
// soft lockout clocks, the recorded zone temperature, and the speed dwell
// exactly once per step. These scenarios drive a real assembled dwelling so
// those clocks run through the production pipeline rather than a
// self-assembled equipment graph.
// ---------------------------------------------------------------------------

/// A two-speed air-source heat pump with electric backup, spliced into the
/// shared single-zone envelope. At the 15-minute step the coarse-timestep
/// auto-ideal path is active, so the ER demand follows the solver's ideal
/// capacity.
fn assembled_ashp_hpxml() -> String {
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        r#"<PrimarySystems>
             <PrimaryHeatingSystem idref="HeatPump1"/>
             <PrimaryCoolingSystem idref="HeatPump1"/>
           </PrimarySystems>
           <HeatPump>
             <SystemIdentifier id="HeatPump1"/>
             <HeatPumpType>air-to-air</HeatPumpType>
             <HeatPumpFuel>electricity</HeatPumpFuel>
             <HeatingCapacity>36000.0</HeatingCapacity>
             <CoolingCapacity>36000.0</CoolingCapacity>
             <CompressorType>two stage</CompressorType>
             <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.0</Value></AnnualHeatingEfficiency>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>18.0</Value></AnnualCoolingEfficiency>
             <BackupType>integrated</BackupType>
             <BackupSystemFuel>electricity</BackupSystemFuel>
             <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
             <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
           </HeatPump>"#,
        68.0,
        78.0,
    ))
}

/// A two-speed central air conditioner, sized below the envelope's design load
/// so the zone keeps warming while it cools.
fn assembled_two_speed_ac_hpxml() -> String {
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        r#"<CoolingSystem>
             <SystemIdentifier id="CoolingSystem1"/>
             <CoolingSystemType>central air conditioner</CoolingSystemType>
             <CoolingSystemFuel>electricity</CoolingSystemFuel>
             <CoolingCapacity>4000.0</CoolingCapacity>
             <CompressorType>two stage</CompressorType>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>18.0</Value></AnnualCoolingEfficiency>
             <SensibleHeatFraction>0.73</SensibleHeatFraction>
           </CoolingSystem>"#,
        50.0,
        65.0,
    ))
}

/// Build an assembled ASHP dwelling under a constant outdoor temperature and
/// arm the ER hard lockout by raising the heating setpoint from a Step 2 actor
/// on step 1, matching the OCHRE setpoint-raise trigger.
fn ashp_dwelling_with_setpoint_raise(
    outdoor_c: f64,
    overrides: serde_json::Value,
) -> (tempfile::TempDir, Dwelling) {
    // The 4 C cold-start deadband places the initial zone far enough below
    // setpoint that the step-0 ideal load calls the backup element while the
    // heat pump alone still lifts the zone during the subsequent lockout.
    let (dir, mut dwelling) = hvac_assembled::build_with_overrides_and_deadband(
        &assembled_ashp_hpxml(),
        outdoor_c,
        overrides,
        4.0,
    );
    dwelling
        .add_actor(Box::new(OneShotActor::new(
            "er_setpoint_raise",
            1,
            DispatchRequest {
                target: DispatchTarget::ByName(Arc::from("ASHP Heater")),
                signal: ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(24.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                priority: PriorityTier::UserOverride,
            },
        )))
        .expect("the setpoint-raise actor registers");
    (dir, dwelling)
}

fn ashp_mode(dwelling: &Dwelling) -> OperatingMode {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .and_then(|eq| eq.core_output().state.operating_mode)
        .unwrap_or(OperatingMode::Off)
}

fn er_engaged(mode: OperatingMode) -> bool {
    matches!(
        mode,
        OperatingMode::HeatingER | OperatingMode::HeatingHPAndER
    )
}

/// The ASHP's served-zone temperature from the environment the next step reads.
fn ashp_zone_temp(dwelling: &Dwelling) -> f64 {
    dwelling.latest_env().zones[0].temperature_c
}

/// A configured ER hard lockout holds the backup element off for exactly its
/// duration once a Step 2 actor raises the setpoint, then releases. The
/// lockout clock advances once per step: a committing Step 1c pass would burn
/// two steps of lockout per timestep and release one step early.
#[test]
fn ashp_er_hard_lockout_holds_for_the_configured_steps_in_a_dwelling() {
    // 1800 s at the 900 s step is two steps; soft = hard makes the soft stage
    // inert so the release step isolates the hard clock. The -20 C outdoor
    // temperature puts the base load above that of the best stage so the
    // backup element legitimately runs before the setpoint raise.
    let (_dir, mut dwelling) = ashp_dwelling_with_setpoint_raise(
        -20.0,
        serde_json::json!({"ASHP Heater": {
            "er_hard_lockout_time_s": 1800.0,
            "er_soft_lockout_time_s": 1800.0,
            "er_lockout_temp_c": 10.0,
            "hp_lockout_temp_c": -50.0,
            "er_setpoint_offset_c": 0.0,
        }}),
    );

    let mut modes = Vec::new();
    for _ in 0..4 {
        dwelling.step().expect("the assembled dwelling steps");
        modes.push(ashp_mode(&dwelling));
    }

    assert!(
        er_engaged(modes[0]),
        "the backup element must run before the setpoint raise, got {:?}",
        modes[0]
    );
    assert!(
        !er_engaged(modes[1]) && !er_engaged(modes[2]),
        "the 1800 s hard lockout must hold the backup element off for exactly \
         two 900 s steps, got {:?}",
        modes
    );
    assert!(
        er_engaged(modes[3]),
        "the backup element must be allowed after the hard lockout expires, got {:?}",
        modes[3]
    );
}

/// A long soft lockout releases on the first step whose zone temperature
/// declines. The hard stage holds for its own duration; the soft stage then
/// holds only while the zone is still rising or plateaued.
#[test]
fn ashp_er_soft_lockout_releases_on_the_first_declining_zone_step_in_a_dwelling() {
    let (_dir, mut dwelling) = ashp_dwelling_with_setpoint_raise(
        -40.0,
        serde_json::json!({"ASHP Heater": {
            "er_hard_lockout_time_s": 1800.0,
            "er_soft_lockout_time_s": 7200.0,
            "er_lockout_temp_c": 10.0,
            "hp_lockout_temp_c": -50.0,
            "er_setpoint_offset_c": 0.0,
        }}),
    );

    // The zone the committing pass compares is the environment zone at the
    // step's start, so record it before each step alongside the committed mode.
    let mut modes = Vec::new();
    let mut env_zones = Vec::new();
    for _ in 0..4 {
        env_zones.push(ashp_zone_temp(&dwelling));
        dwelling.step().expect("the assembled dwelling steps");
        modes.push(ashp_mode(&dwelling));
    }

    assert!(
        er_engaged(modes[0]),
        "the backup element must run before the setpoint raise, got {modes:?}"
    );
    assert!(
        !er_engaged(modes[1]) && !er_engaged(modes[2]),
        "the hard stage must hold for its own two steps before natural release is possible: {modes:?}"
    );
    let release = (1..modes.len())
        .find(|&step| er_engaged(modes[step]))
        .unwrap_or_else(|| {
            panic!("the soft lockout must release once the zone temperature declines: {modes:?}")
        });
    let first_post_hard_decline = (3..env_zones.len())
        .find(|&step| env_zones[step] < env_zones[step - 1])
        .unwrap_or_else(|| {
            panic!(
                "the fixture must decline after the hard stage so natural release is isolated: {env_zones:?}"
            )
        });
    assert_eq!(
        release, first_post_hard_decline,
        "the soft lockout must release on the first post-hard declining zone step, \
         not a plateau or the later timeout: modes={modes:?}, zones={env_zones:?}"
    );
}

/// A configured soft timeout holds the backup element off for exactly its
/// duration while the zone keeps rising, then releases.
#[test]
fn ashp_er_soft_timeout_holds_for_the_configured_steps_in_a_dwelling() {
    // hard = 1800 s (2 steps), soft = 5400 s (6 steps): the pair holds the ER
    // off for six steps and releases on the seventh.
    let (_dir, mut dwelling) = ashp_dwelling_with_setpoint_raise(
        -20.0,
        serde_json::json!({"ASHP Heater": {
            "er_hard_lockout_time_s": 1800.0,
            "er_soft_lockout_time_s": 5400.0,
            "er_lockout_temp_c": 10.0,
            "hp_lockout_temp_c": -50.0,
            "er_setpoint_offset_c": 0.0,
        }}),
    );

    let mut modes = Vec::new();
    let mut env_zones = Vec::new();
    for _ in 0..8 {
        env_zones.push(ashp_zone_temp(&dwelling));
        dwelling.step().expect("the assembled dwelling steps");
        modes.push(ashp_mode(&dwelling));
    }

    assert!(
        er_engaged(modes[0]),
        "the backup element must run before the setpoint raise, got {:?}",
        modes[0]
    );
    assert!(
        modes[1..7].iter().all(|mode| !er_engaged(*mode)),
        "the 5400 s soft timeout must hold the backup element off for six 900 s \
         steps, got {:?}",
        modes
    );
    assert!(
        (3..=7).all(|step| env_zones[step] >= env_zones[step - 1]),
        "the timeout fixture must keep the zone non-declining after the hard stage, \
         so natural release cannot satisfy the assertion: {env_zones:?}"
    );
    assert!(
        er_engaged(modes[7]),
        "the backup element must be allowed once the soft timeout expires, got {:?}",
        modes
    );
}

/// A 60 s two-speed cooler follows the solver-driven ideal bracket: under an
/// over-capacity call the first cooling step lands on the top stage instead of
/// the retired non-ideal `TwoSpeedTime` low-stage cycle start.
#[test]
fn two_speed_cooling_follows_the_solver_bracket_at_60s_in_a_dwelling() {
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
        &assembled_two_speed_ac_hpxml(),
        40.0,
        serde_json::json!({"Air Conditioner": {"speed_control_mode": "TwoSpeedTime"}}),
        chrono::Duration::seconds(60),
    );

    let mut observations = Vec::new();
    for _ in 0..120 {
        dwelling.step().expect("the assembled dwelling steps");
        let (mode, speed) = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Air Conditioner")
            .map(|eq| {
                (
                    eq.core_output().state.operating_mode,
                    eq.telemetry().get(tk::SPEED_INDEX).unwrap_or(f64::NAN),
                )
            })
            .expect("the assembled dwelling carries the Air Conditioner");
        observations.push((mode, speed));
    }

    let first_cooling_speed = observations
        .iter()
        .find(|(mode, _)| *mode == Some(OperatingMode::Cooling))
        .map(|(_, speed)| *speed)
        .expect("the cooler must run at least one cooling step in the hot window");
    assert_eq!(
        first_cooling_speed, 1.0,
        "the 60 s over-capacity call must take the solver's top stage, not a \
         low-stage cycle start, got {observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|(mode, speed)| *mode == Some(OperatingMode::Cooling) && *speed == 1.0),
        "the assembled 60 s cooler must reach the top stage, got {observations:?}"
    );
}

// ---------------------------------------------------------------------------
// Assembled heat pump water heater control timing.
//
// The Step 1c prepare_control no-op, the committing Step 2a update_control,
// and each 300 s substep's own control pass run the heat pump water heater's
// transition table several times per coarse step. The table must settle to a
// single dispatch so the compressor timers advance once per substep, the
// demand-response countdown decrements once per outer step, and ordinary
// operation suppresses the backup element. These scenarios drive the committed
// cz4a fixture (ASHP plus heat pump water heater) through the real pipeline.
// ---------------------------------------------------------------------------

/// The committed cz4a fixture (ASHP plus heat pump water heater) built through
/// the production `Dwelling::from_config` at the given step and duration.
fn hpwh_fixture_dwelling(time_res: chrono::Duration, duration: chrono::Duration) -> Dwelling {
    let project_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = project_root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let start_time = chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
        .expect("the fixture start parses");
    let config = DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration,
                time_res,
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("the HPWH fixture dwelling builds")
}

/// The index of the dwelling's heat pump water heater.
fn hpwh_index(dwelling: &Dwelling) -> usize {
    dwelling
        .equipment()
        .iter()
        .position(|eq| eq.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
        .expect("the fixture carries a heat pump water heater")
}

fn hpwh_telemetry(dwelling: &Dwelling, index: usize, key: &str) -> f64 {
    dwelling.equipment()[index]
        .telemetry()
        .get(key)
        .unwrap_or_else(|| panic!("the heat pump water heater publishes '{key}'"))
}

/// Step the dwelling until the heat pump water heater's compressor is drawing
/// power, so a control-timing assertion is not vacuous on an idle unit. Returns
/// the index of the heat pump water heater.
fn step_until_compressor_runs(dwelling: &mut Dwelling, max_steps: usize) -> usize {
    let index = hpwh_index(dwelling);
    for _ in 0..max_steps {
        dwelling.step().expect("the dwelling steps");
        if hpwh_telemetry(dwelling, index, tk::COMPRESSOR_POWER_W) > 0.0 {
            return index;
        }
    }
    panic!("the fixture must reach an active compressor call within {max_steps} steps")
}

/// A coarse step runs control once in Step 2a and again in substep 0, so a
/// demand-response countdown that lived in control would burn two steps of the
/// event per outer step and release early. The 7200 s event must shed exactly
/// two 3600 s outer steps and release on the third.
#[test]
fn hpwh_demand_response_sheds_exactly_its_outer_step_window() {
    let mut dwelling =
        hpwh_fixture_dwelling(chrono::Duration::hours(1), chrono::Duration::hours(24));
    let index = step_until_compressor_runs(&mut dwelling, 24);

    dwelling.apply_control(
        "Heat Pump Water Heater",
        ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(7200.0),
        },
    );

    let mut shed = Vec::new();
    for _ in 0..3 {
        dwelling.step().expect("the dwelling steps");
        shed.push(
            hpwh_telemetry(&dwelling, index, tk::COMPRESSOR_POWER_W) == 0.0
                && hpwh_telemetry(&dwelling, index, tk::BACKUP_ELEMENT_POWER_W) == 0.0,
        );
    }
    assert_eq!(
        shed,
        vec![true, true, false],
        "a 7200 s GridEmergency must shed exactly two 3600 s outer steps and release \
         on the third; the countdown decrements once per step"
    );
}

/// Ordinary coarse operation keeps the backup element off over a day in which
/// the compressor runs. The full-year Python reproducer owns the original
/// full-hour latch regression; this assembled smoke test guards the same
/// dispatch contract through the Rust pipeline without duplicating that run.
#[test]
fn hpwh_coarse_dwelling_keeps_backup_off_during_ordinary_operation() {
    let mut dwelling =
        hpwh_fixture_dwelling(chrono::Duration::hours(1), chrono::Duration::hours(24));
    let index = hpwh_index(&dwelling);

    let mut compressor_steps = 0;
    for hour in 0..24 {
        dwelling.step().expect("the dwelling steps");
        if hpwh_telemetry(&dwelling, index, tk::COMPRESSOR_POWER_W) > 0.0 {
            compressor_steps += 1;
        }
        assert_eq!(
            hpwh_telemetry(&dwelling, index, tk::BACKUP_ELEMENT_POWER_W),
            0.0,
            "hour {hour}: the coarse step must not dispatch the backup element"
        );
    }
    assert!(
        compressor_steps > 0,
        "the fixture must run the compressor at least one step so the backup check is \
         not vacuous"
    );
}

/// The fixture's time-indexed schedule sources return the same value on a
/// per-substep re-read, so this checks coarse/fine schedule-row alignment over
/// multiple hours. Stateful cursor single-advance discipline is covered at the
/// equipment level.
#[test]
fn hpwh_coarse_step_holds_the_schedule_draw_across_substeps() {
    let mut coarse = hpwh_fixture_dwelling(chrono::Duration::hours(1), chrono::Duration::hours(24));
    let mut fine = hpwh_fixture_dwelling(chrono::Duration::minutes(5), chrono::Duration::hours(24));
    let coarse_index = hpwh_index(&coarse);
    let fine_index = hpwh_index(&fine);

    let mut loaded_hours = 0;
    for hour in 0..24 {
        coarse.step().expect("the coarse dwelling steps");
        let coarse_draw = hpwh_telemetry(&coarse, coarse_index, tk::DRAW_FLOW_RATE_KG_S);
        for substep in 0..12 {
            fine.step().expect("the fine dwelling steps");
            let fine_draw = hpwh_telemetry(&fine, fine_index, tk::DRAW_FLOW_RATE_KG_S);
            assert!(
                (coarse_draw - fine_draw).abs() <= 1e-12,
                "hour {hour} substep {substep}: the coarse step's schedule draw {coarse_draw} \
                 kg/s must equal the fine step's {fine_draw} kg/s"
            );
        }
        if coarse_draw > 0.0 {
            loaded_hours += 1;
        }
    }
    assert!(
        loaded_hours > 0,
        "the fixture schedule must drive a hot-water draw on some hour so the comparison is \
         not vacuous"
    );
}

/// A broadcast active DR signal skips a not-addressable HVAC unit as structured
/// expected non-delivery, and because the skipped unit never enters the
/// cross-pass priority ledger, a lower-priority local comfort control emitted
/// later in the same timestep still reaches it.
#[test]
fn broadcast_active_dr_skips_not_addressable_unit_and_keeps_later_comfort_control() {
    let hpxml = hvac_assembled::two_electric_baseboards();
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 0.0);
    let mut heating_units: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == EndUse::HVAC_HEATING)
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    heating_units.sort();
    assert_eq!(heating_units.len(), 2, "the fixture carries two baseboards");
    let addressable = heating_units[0].clone();
    let not_addressable = heating_units[1].clone();

    dwelling
        .update_hvac_controller(
            &addressable,
            hares_types::HvacControllerUpdate {
                remote_dr_addressable: Some(true),
                ..Default::default()
            },
        )
        .expect("the addressable update applies");
    dwelling
        .update_hvac_controller(
            &not_addressable,
            hares_types::HvacControllerUpdate {
                remote_dr_addressable: Some(false),
                ..Default::default()
            },
        )
        .expect("the not-addressable update applies");
    dwelling.take_warnings();

    dwelling.queue_end_use_control(
        EndUse::HVAC_HEATING,
        ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        },
    );
    let comfort = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(-50.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    };
    let comfort_priority = PriorityTier::from(&comfort);
    assert_eq!(comfort_priority, PriorityTier::UserOverride);
    dwelling
        .add_actor(Box::new(OneShotActor::new(
            "comfort_control",
            0,
            DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(not_addressable.as_str())),
                signal: comfort,
                priority: comfort_priority,
            },
        )))
        .expect("the comfort actor registers");

    dwelling.step().expect("the dispatch step runs");
    let warnings = dwelling.take_warnings();
    assert!(
        warnings
            .iter()
            .all(|warning| warning.source.as_ref() != "control"),
        "the skipped broadcast emits no control warning: {warnings:?}"
    );
    assert_eq!(
        dwelling.health().rejected_control_signals,
        0,
        "the skipped broadcast is not a rejection"
    );
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    assert_eq!(telemetry.dr_non_addressable_signals, 1.0);
    let position = |name: &str| {
        telemetry
            .equipment_names
            .iter()
            .position(|candidate| candidate == name)
            .expect("the named unit is in telemetry")
    };
    assert_eq!(
        telemetry.equipment_remote_dr_addressable[position(&addressable)],
        1.0
    );
    assert_eq!(
        telemetry.equipment_remote_dr_addressable[position(&not_addressable)],
        0.0
    );

    let by_name = |name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .expect("the named unit is present")
    };
    let addressable_state = by_name(&addressable)
        .thermostat_setpoint_state()
        .expect("the addressable baseboard reports setpoint state");
    assert!(
        addressable_state.runtime_heating_c.is_some(),
        "the addressable unit receives the DR offset"
    );
    let not_addressable_state = by_name(&not_addressable)
        .thermostat_setpoint_state()
        .expect("the skipped baseboard reports setpoint state");
    assert_eq!(
        not_addressable_state.effective_heating_c(),
        Some(-50.0),
        "the later lower-priority comfort control still applies to the skipped unit"
    );
}

/// Minimal `ExecutionStage::Independent` internal-gain equipment matching the
/// execution stage of ResStock appliances, lighting, and plug loads.
struct TransientIndependentGain {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    zone: hares_types::ZoneId,
    /// Sensible watts deposited on each step index (0 W beyond the slice).
    schedule_w: Vec<f64>,
    step_index: usize,
}

impl TransientIndependentGain {
    fn new(name: &str, zone: hares_types::ZoneId, schedule_w: Vec<f64>) -> Self {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(0x7099),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("TransientAppliance"),
            zone: Some(zone),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::empty(),
            telemetry_fields: Vec::new(),
            zone_type: None,
        };
        Self {
            descriptor,
            ports: vec![PortDeclaration::thermal(zone)],
            telemetry: Telemetry::default(),
            core_output: CoreOutput::default(),
            zone,
            schedule_w,
            step_index: 0,
        }
    }

    fn with_end_use(mut self, end_use: EndUse) -> Self {
        self.descriptor.end_use = end_use;
        self
    }
}

impl Equipment for TransientIndependentGain {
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
        &self.ports
    }

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &EnvironmentState,
    ) -> hares_equipment::Result<()> {
        Ok(())
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        OperatingMode::On
    }

    fn step(
        &mut self,
        _env: &EnvironmentState,
        _dt: Duration,
        ports: &mut PortSlots,
    ) -> hares_equipment::Result<()> {
        let total_w = self.schedule_w.get(self.step_index).copied().unwrap_or(0.0);
        self.step_index += 1;
        if total_w != 0.0 {
            // OpenStudio-HPXML residential appliance split: 40% convective, 60% radiant.
            ports.accumulate(&PortContribution::Thermal {
                zone: self.zone,
                category: hares_types::ThermalCategory::InternalGain,
                sensible_gain_w: total_w * 0.4,
                latent_gain_w: 0.0,
                radiant_gain_w: total_w * 0.6,
            })?;
        }
        Ok(())
    }

    fn reset_stochastic_state(&mut self) {
        self.step_index = 0;
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> hares_equipment::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _state: &[u8]) -> hares_equipment::Result<()> {
        Ok(())
    }

    fn apply_signal(&mut self, _signal: &ControlSignal) -> hares_equipment::Result<()> {
        Ok(())
    }

    fn set_site_export_allowances(
        &mut self,
        _allowances: hares_equipment::EquipmentSiteExportAllowances,
    ) -> hares_equipment::Result<()> {
        Ok(())
    }
}

/// A transient `ExecutionStage::Independent` appliance load turning off during
/// steady hot weather must not cause the ideal-capacity cooling solve to
/// overcool past the thermostat cut-out and drop cooling to zero on the next
/// step.
#[test]
fn transient_independent_load_dropoff_does_not_cause_ideal_cooling_dropout() {
    let cooling_setpoint_f = 75.0;
    let cooling_setpoint_c = (cooling_setpoint_f - 32.0) * 5.0 / 9.0;
    let ac = r#"<CoolingSystem>
        <SystemIdentifier id="AC1"/>
        <CoolingSystemType>central air conditioner</CoolingSystemType>
        <CoolingSystemFuel>electricity</CoolingSystemFuel>
        <CoolingCapacity>36000</CoolingCapacity>
        <CompressorType>single stage</CompressorType>
        <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
    </CoolingSystem>"#;
    let hpxml =
        hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(ac, 68.0, cooling_setpoint_f));
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 38.0);

    // Steady baseline for 12 steps (3 h), then a +2000 W transient appliance
    // gain (40% convective / 60% radiant, matching OpenStudio-HPXML appliances)
    // for 2 steps (steps 12..14), then back to 0 W while outdoor weather stays
    // at 38 C.
    let mut schedule_w = vec![0.0; 12];
    schedule_w.extend_from_slice(&[2000.0, 2000.0]);
    dwelling
        .add_equipment(Box::new(TransientIndependentGain::new(
            "transient-appliance",
            hares_types::ZoneId(1),
            schedule_w,
        )))
        .expect("transient appliance registers");

    let mut trace = Vec::new();
    for step_idx in 0..17 {
        let step = dwelling.step().expect("step runs");
        let t_zone = step.zone_temperatures_c[0].1;
        trace.push((step_idx, t_zone, step.hvac_cooling_w));
    }

    // Confirm steady cooling was active before the transient pulse.
    assert!(
        trace[11].2 > 500.0,
        "expected steady cooling before pulse, trace={trace:?}"
    );

    // Across the drop-off step (14) and the following step (15), cooling must
    // stay active under continuous 38 C outdoor heat and hold the zone within
    // 0.5 K of the 23.89 C cooling setpoint rather than overcooling into a
    // zero-cooling dropout and temperature spike.
    for &(step_idx, t_zone, cooling_w) in &trace[14..=16] {
        assert!(
            cooling_w > 500.0,
            "step {step_idx}: ideal cooling dropped out to {cooling_w:.1} W \
             (T={t_zone:.3} C, setpoint={cooling_setpoint_c:.3} C); trace={trace:?}"
        );
        assert!(
            (t_zone - cooling_setpoint_c).abs() <= 0.5,
            "step {step_idx}: zone temperature {t_zone:.3} C drifted more than 0.5 K \
             from cooling setpoint {cooling_setpoint_c:.3} C (cool={cooling_w:.1} W); \
             trace={trace:?}"
        );
    }
}

/// The observer's dispatch capture includes the ideal capacity re-solved from
/// the current non-HVAC ports immediately before thermal delivery.
#[cfg(feature = "observe")]
#[test]
fn observed_pre_thermal_refresh_records_the_resolved_ideal_capacity() {
    let ac = r#"<CoolingSystem>
        <SystemIdentifier id="AC1"/>
        <CoolingSystemType>central air conditioner</CoolingSystemType>
        <CoolingSystemFuel>electricity</CoolingSystemFuel>
        <CoolingCapacity>36000</CoolingCapacity>
        <CompressorType>single stage</CompressorType>
        <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
    </CoolingSystem>"#;
    let hpxml = hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(ac, 68.0, 75.0));
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 38.0);
    dwelling.enable_observer(4);
    let mut schedule_w = vec![0.0; 12];
    schedule_w.push(2_000.0);
    dwelling
        .add_equipment(Box::new(TransientIndependentGain::new(
            "observed-transient-appliance",
            hares_types::ZoneId(1),
            schedule_w,
        )))
        .expect("transient appliance registers");

    for _ in 0..12 {
        dwelling.step().expect("the baseline step runs");
    }
    let refreshed_step = dwelling.step().expect("the refreshed step runs");
    let snapshots = dwelling.drain_observations();
    let signals = &snapshots
        .last()
        .expect("the observer holds the refreshed step")
        .phases
        .post_dispatch
        .as_ref()
        .expect("the dispatch capture exists")
        .signals;
    let expected_capacity_w = -refreshed_step.hvac_cooling_w;
    let resolved = signals
        .iter()
        .find(|dispatched| {
            matches!(
                dispatched.signal,
                ControlSignal::IdealCapacity { capacity_w, .. }
                if (capacity_w - expected_capacity_w).abs() < 1e-6
            )
        })
        .expect("the capture contains the refreshed request that drove cooling delivery");
    assert!(resolved.delivered);
}

/// Two central air conditioners each serving half the cooling load, so the
/// roster freezes a sequential cooling group with both real members.
fn two_cooling_systems_hpxml() -> String {
    let cooling = |id: &str| {
        format!(
            r#"<CoolingSystem>
                 <SystemIdentifier id="{id}"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 <CoolingCapacity>36000</CoolingCapacity>
                 <CompressorType>single stage</CompressorType>
                 <FractionCoolLoadServed>0.5</FractionCoolLoadServed>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
               </CoolingSystem>"#
        )
    };
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        &format!(
            "<PrimarySystems><PrimaryCoolingSystem idref=\"CoolingSystem1\"/></PrimarySystems>{}{}",
            cooling("CoolingSystem1"),
            cooling("CoolingSystem2")
        ),
        68.0,
        75.0,
    ))
}

fn run_coordinated_transient_dropoff(hpxml: &str, gain_end_use: EndUse, label: &str) {
    let cooling_setpoint_f = 75.0;
    let cooling_setpoint_c = (cooling_setpoint_f - 32.0) * 5.0 / 9.0;
    let (_dir, mut dwelling) = hvac_assembled::build_with_export_limit(hpxml, 38.0, 0.0);
    let mut schedule_w = vec![0.0; 12];
    schedule_w.extend_from_slice(&[2000.0, 2000.0]);
    let mut equipment = TransientIndependentGain::new(
        "transient-coordinated-gain",
        hares_types::ZoneId(1),
        schedule_w,
    );
    if gain_end_use == EndUse::GENERATOR {
        equipment = equipment.with_end_use(EndUse::GENERATOR);
    }
    dwelling
        .add_equipment(Box::new(equipment))
        .expect("transient equipment registers");

    let mut trace = Vec::new();
    for step_idx in 0..17 {
        let step = dwelling.step().expect("step runs");
        trace.push((step_idx, step.zone_temperatures_c[0].1, step.hvac_cooling_w));
    }
    assert!(
        trace[11].2 > 500.0,
        "{label}: expected steady cooling before pulse, trace={trace:?}"
    );
    for &(step_idx, t_zone, cooling_w) in &trace[14..=16] {
        assert!(
            cooling_w > 500.0,
            "{label}: step {step_idx}: cooling dropped out to {cooling_w:.1} W \
             (T={t_zone:.3} C, setpoint={cooling_setpoint_c:.3} C); trace={trace:?}"
        );
        assert!(
            (t_zone - cooling_setpoint_c).abs() <= 0.5,
            "{label}: step {step_idx}: zone temperature {t_zone:.3} C drifted more than \
             0.5 K from cooling setpoint {cooling_setpoint_c:.3} C; trace={trace:?}"
        );
    }
}

/// In the coordinated pipeline, a transient Independent load turning off must
/// not overcool past the thermostat cut-out and drop cooling on the next step.
#[test]
fn coordinated_independent_load_dropoff_does_not_cause_ideal_cooling_dropout() {
    let ac = r#"<CoolingSystem>
        <SystemIdentifier id="AC1"/>
        <CoolingSystemType>central air conditioner</CoolingSystemType>
        <CoolingSystemFuel>electricity</CoolingSystemFuel>
        <CoolingCapacity>36000</CoolingCapacity>
        <CompressorType>single stage</CompressorType>
        <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
    </CoolingSystem>"#;
    let hpxml = hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(ac, 68.0, 75.0));
    run_coordinated_transient_dropoff(&hpxml, EndUse::OTHER, "coordinated ordinary thermal");
}

/// The sequential HVAC group path in the coordinated pipeline shares the same
/// pre-thermal refresh: a transient Independent load turning off must not drop
/// cooling for the grouped members.
#[test]
fn coordinated_sequential_hvac_load_dropoff_does_not_cause_cooling_dropout() {
    let hpxml = two_cooling_systems_hpxml();
    run_coordinated_transient_dropoff(&hpxml, EndUse::OTHER, "coordinated sequential HVAC");
}

/// A deferred coordinated source's thermal gain (a generator's waste heat)
/// turning off must not leave a stale late-arrival delta that overcools the
/// zone and drops cooling on the next step.
#[test]
fn coordinated_generator_gain_dropoff_does_not_cause_ideal_cooling_dropout() {
    let ac = r#"<CoolingSystem>
        <SystemIdentifier id="AC1"/>
        <CoolingSystemType>central air conditioner</CoolingSystemType>
        <CoolingSystemFuel>electricity</CoolingSystemFuel>
        <CoolingCapacity>36000</CoolingCapacity>
        <CompressorType>single stage</CompressorType>
        <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
    </CoolingSystem>"#;
    let hpxml = hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(ac, 68.0, 75.0));
    run_coordinated_transient_dropoff(&hpxml, EndUse::GENERATOR, "coordinated deferred source");
}
