//! Regression coverage for equipment identity in the dwelling assembly path.
//!
//! Every equipment constructor defaults its descriptor id when the config
//! carries no explicit id, and nothing in the dwelling assembly path
//! overrides that default, so all equipment instances built from real HPXML
//! share a single `EquipmentId`. Every `EquipmentId`-keyed map then
//! collapses to one entry — the per-step core-output snapshot keeps only
//! whichever equipment was inserted last — and observation-driven actors
//! (the EV driver, the battery management actor) read the wrong equipment's
//! state. For the EV driver that means never seeing its own SOC: its belief
//! decays until every trip is cancelled as "out of range" while the
//! physical pack sits at its charge target.
//!
//! Two invariants pin this from opposite ends:
//!
//! 1. `equipment_core_has_one_entry_per_equipment` — the structural rule:
//!    each equipment instance in a dwelling built through the real assembly
//!    path must have its own entry in the `EquipmentId`-keyed core-output
//!    map, so a lookup keyed by equipment can never return another
//!    equipment's state. This fails for an id collision in any equipment
//!    type, not just the one whose symptom was reported.
//! 2. `nightly_strategy_keeps_ev_charged_over_long_horizon` — the
//!    observable behaviour that collapses without it: over a 45-day horizon
//!    a Nightly charging strategy must keep the pack topped up and must
//!    never cancel a trip. The horizon matters: observation belief drift is
//!    slow (roughly 0.13 SOC per driving day), so short-horizon tests pass
//!    while the long run still fails.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::actors::{BatteryManagementActor, BmsParams};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig, SimulationEngine};
use hares_equipment::config::ConfigValue;
use hares_equipment::{
    DuctConfig, ElectricFurnaceConfig, Equipment, EquipmentConfig, EquipmentRegistry,
    HvacSetpointConfig,
};
use hares_types::telemetry_keys as tk;
use hares_types::{
    BmsMode, ControlCapabilities, CoreCapabilities, CoreOutput, DomainId, ElectricPower, EndUse,
    EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, GridExportRule,
    HaresError, OperatingMode, PortSlots, Soc, Telemetry, TelemetryField, ZoneId,
};

mod common;

/// 900 s timestep → 96 rows per simulated day in the output CSV.
const STEPS_PER_DAY: usize = 96;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// ResStock bldg0000007 fixture directory.
fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000007")
}

/// A home with a vented attic and a vented crawlspace besides the
/// conditioned zone. The HVAC serves the conditioned zone and its
/// crawlspace duct zone, and the water heater sits in the crawlspace, so
/// the attic is a real environment zone with no thermal declarant at
/// assembly.
fn fixture_dir_with_unserved_zones() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000013")
}

/// Injects a 75 kWh / 11.5 kW Level-2 EV into the fixture's `<Systems>`
/// element, matching the reported scenario.
fn inject_ev(hpxml: &str) -> String {
    common::inject_published_ev(hpxml, "ReproEVVehicle", "ReproEV1")
}

/// Writes the EV-injected fixture HPXML into `dir` and returns its path.
fn write_fixture_hpxml(dir: &Path) -> PathBuf {
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let path = dir.join("bldg0000007_ev.xml");
    std::fs::write(&path, inject_ev(&src)).expect("write injected HPXML");
    path
}

fn sim_config(duration: Duration, csv_path: Option<PathBuf>, verbosity: u8) -> SimulationConfig {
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
        reports: csv_path
            .into_iter()
            .map(|path| hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(verbosity),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Csv {
                    path,
                    overwrite: false,
                },
            })
            .collect(),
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
    hpxml: &Path,
    sim: SimulationConfig,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, overrides, 100, None),
        zone_manifest: None,
    }
}

#[test]
fn equipment_core_has_one_entry_per_equipment() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let config = dwelling_config(&hpxml, sim_config(Duration::hours(1), None, 0), None);

    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds from fixture");
    // One step so the end-of-step snapshot populates `equipment_core`.
    dwelling.step().expect("first timestep succeeds");

    let equipment_count = dwelling.equipment().len();
    assert!(
        equipment_count > 1,
        "fixture must assemble multiple equipment for this invariant to bite, \
         got {equipment_count}"
    );

    let core_entries = dwelling.latest_env().equipment_core.len();
    assert_eq!(
        core_entries, equipment_count,
        "equipment_core must hold one entry per equipment instance so \
         EquipmentId-keyed lookups address the right equipment; \
         {equipment_count} equipment collapsed into {core_entries} entries — \
         equipment identity collides in the dwelling assembly path"
    );
}

#[test]
fn nightly_strategy_keeps_ev_charged_over_long_horizon() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("ev_nightly_45day.csv");

    // Nightly charging strategy: charge to 90% between 22:00 and 06:00.
    let nightly = serde_json::json!({"Nightly": {
        "off_peak_start_hour": 22.0,
        "off_peak_end_hour": 6.0,
        "target_soc": 0.90,
    }});
    let overrides = serde_json::json!({
        "EV": { "charging_strategy": nightly.to_string() }
    });

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(45), Some(csv_path.clone()), 5),
        Some(overrides),
    );
    SimulationEngine::new()
        .run(config)
        .expect("engine.run should succeed");

    let (charge_days, cancelled_max) = summarize_ev_run(&csv_path);

    // With working SOC observation the pack is topped to 0.90 (67.5 kWh of
    // 75 kWh) every night against a ~9.8 kWh daily trip, so a real charging
    // session lands on the vast majority of the 45 days.
    assert!(
        charge_days >= 30,
        "Nightly(22:00-06:00, target 0.90) must top the pack up on most of \
         45 days, got {charge_days} charge-days"
    );
    // A nightly-topped pack never runs out of range: no trip may ever be
    // cancelled.
    assert_eq!(
        cancelled_max, 0.0,
        "no trip should be cancelled with a nightly-topped 75 kWh pack, \
         drive_cancelled peaked at {cancelled_max}"
    );
}

/// Scans the run's CSV output: the number of days on which the EV pack's
/// stored energy actually rose, and the peak of the driver's drive-cancelled
/// counter — the shared charging-isolating metric (see
/// `common::ev_charge_days_and_peak_cancelled`; the pre-fix local copy
/// counted any day with > 1 kWh of positive port power, which a heater-only
/// day also satisfies).
fn summarize_ev_run(csv_path: &Path) -> (usize, f64) {
    common::ev_charge_days_and_peak_cancelled(csv_path, STEPS_PER_DAY)
}

// ===========================================================================
// Entrance-uniform identity coverage
// ===========================================================================
//
// The tests above pin the assembly-path rule and the reported symptom. The
// tests below pin the identity contract at every entrance equipment can
// enter a dwelling, the validation arms, determinism, the checkpoint
// round-trip, the second misbound observation actor (the BMS), and the
// range-anxiety override's raise side through real assembly.

/// A second ResStock fixture with a different equipment mix, for the
/// behavioral-breadth arm.
///
/// Constraint: must be a warm-climate fixture. The EV model's cold-pack
/// charge derate (`linear_temp_derate` below `min_charge_temp_c`)
/// legitimately blocks charging through a cold winter — verified on
/// bldg0000002 (G0900090, January mean −3.4 °C): the pack pins at its
/// post-drain floor with zero charging while the derate is 0, which is the
/// thermal model working, not an identity failure. The identity mechanism
/// under test is fixture-independent (the structural gates prove it on any
/// assembly); this behavioral arm needs the charge path physically open.
fn second_fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000006")
}

/// Resolve the fixture's weather file: the HPXML `<Name>` starting with `G`
/// is the weather station id; fall back to any file in the weather dir.
fn weather_for(bldg_dir: &Path) -> PathBuf {
    let xml = std::fs::read_to_string(bldg_dir.join("home.xml")).expect("fixture home.xml");
    let fips = xml
        .lines()
        .find_map(|line| {
            let s = line.find("<Name>")?;
            let inner = &line[s + 6..];
            let e = inner.find("</Name>")?;
            let n = inner[..e].trim();
            (n.starts_with('G')).then(|| n.to_string())
        })
        .unwrap_or_default();
    let wdir = project_root().join("tests/fixtures/resstock/2025.1/weather");
    [format!("{fips}_2018.csv"), format!("{fips}.csv")]
        .iter()
        .map(|n| wdir.join(n))
        .find(|p| p.exists())
        .unwrap_or_else(|| {
            wdir.read_dir()
                .expect("read weather dir")
                .filter_map(|e| e.ok())
                .find(|e| e.path().is_file())
                .map(|e| e.path())
                .expect("no weather file found")
        })
}

/// Build a fixture dwelling through the real assembly path, optionally with
/// the EV injected and user overrides applied.
fn build_fixture_dwelling(
    bldg_dir: &Path,
    with_ev: bool,
    overrides: Option<serde_json::Value>,
) -> Dwelling {
    let (config, _tmp) = fixture_dwelling_config(bldg_dir, with_ev, overrides);
    Dwelling::from_config(config).expect("dwelling builds from fixture")
}

/// Build a fixture dwelling config through the real assembly path,
/// optionally with the EV injected and user overrides applied. The
/// `TempDir` holding the injected HPXML is returned with the config — the
/// caller must keep it alive until the dwelling is built.
fn fixture_dwelling_config(
    bldg_dir: &Path,
    with_ev: bool,
    overrides: Option<serde_json::Value>,
) -> (DwellingConfig, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml_path = if with_ev {
        let src = std::fs::read_to_string(bldg_dir.join("home.xml")).expect("home.xml");
        let path = tmp.path().join("fixture_ev.xml");
        std::fs::write(&path, inject_ev(&src)).expect("write injected HPXML");
        path
    } else {
        bldg_dir.join("home.xml")
    };
    (
        DwellingConfig {
            hpxml: InputSource::Path(hpxml_path),
            schedule: Some(InputSource::Path(bldg_dir.join("in.schedules.csv"))),
            weather: WeatherInput::Path(weather_for(bldg_dir)),
            defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
            settings: DwellingSettings::new(
                sim_config(Duration::hours(1), None, 0),
                overrides,
                100,
                None,
            ),
            zone_manifest: None,
        },
        tmp,
    )
}

/// Minimal equipment stub for the `add_equipment` entrance: an electric
/// plug-style load whose descriptor id the test controls. The identity
/// write delegates to the shared guard-checked helper, except when
/// `sabotage_setter` is set — the arm that proves `add_equipment` enforces
/// the write landing instead of assuming it.
struct IdentityFixtureEquipment {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    ports: Vec<hares_types::PortDeclaration>,
    /// When set, `step` writes a real thermal port contribution for this
    /// zone: the behavioral check for port-slot coverage (an uncovered
    /// zone fails the step with "undeclared thermal zone").
    thermal_port_zone: Option<hares_types::ZoneId>,
    /// A constant electric load [kW]: claimed in the core output (with the
    /// ELECTRIC capability declared, the core-contract validator's
    /// requirement) and deposited as the matching port contribution in
    /// `step` — for tests that need a live end-use aggregate contribution.
    electric_load_kw: f64,
    /// The bus the electrical port is declared on and the load is written
    /// to. `BusId::MAIN` unless [`Self::with_electrical_bus`] sets it.
    electrical_bus: hares_types::BusId,
    /// When set, `step` writes a humidity contribution for this zone and the
    /// port declaration carries the matching `Humidity` port.
    humidity_port_zone: Option<hares_types::ZoneId>,
    sabotage_setter: bool,
}

impl IdentityFixtureEquipment {
    fn new(name: &str, id: u32) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(id),
                name: name.to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("IdentityFixtureEquipment"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: vec![TelemetryField::ratio("fixture", "identity fixture")],
                zone_type: None,
            },
            telemetry: Telemetry::with_capacity(1),
            core_output: CoreOutput::default(),
            ports: Vec::new(),
            thermal_port_zone: None,
            electric_load_kw: 0.0,
            electrical_bus: hares_types::BusId::MAIN,
            humidity_port_zone: None,
            sabotage_setter: false,
        }
    }

    fn with_sabotaged_setter(mut self) -> Self {
        self.sabotage_setter = true;
        self
    }

    /// Declare (and step-write) a thermal port for `zone`.
    fn with_thermal_port(mut self, zone: hares_types::ZoneId) -> Self {
        self.ports.push(hares_types::PortDeclaration::thermal(zone));
        self.thermal_port_zone = Some(zone);
        self
    }

    /// Declare the electrical port on `bus_id` and write the electric load
    /// there. A non-main bus exercises the frozen table's bus-id guard.
    fn with_electrical_bus(mut self, bus_id: hares_types::BusId) -> Self {
        self.ports
            .push(hares_types::PortDeclaration::electrical_on_bus(bus_id));
        self.electrical_bus = bus_id;
        self
    }

    /// Declare (and step-write) a humidity port for `zone`.
    fn with_humidity_port(mut self, zone: hares_types::ZoneId) -> Self {
        self.ports
            .push(hares_types::PortDeclaration::humidity(zone));
        self.humidity_port_zone = Some(zone);
        self
    }

    /// Declare a custom-domain port without writing a custom contribution.
    fn with_custom_port(mut self, domain: DomainId) -> Self {
        self.ports
            .push(hares_types::PortDeclaration::custom(domain));
        self
    }

    /// A constant electric load: claimed in the core output and deposited
    /// as the matching electrical port contribution each step. The load is
    /// given in kW (the caller's convenience) and applied in W.
    fn with_electric_load(mut self, kw: f64) -> Self {
        self.electric_load_kw = kw;
        self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC;
        self.core_output.flows.electric_w = Some(ElectricPower::Consumption(kw * 1000.0));
        self
    }

    /// Pose as another end use: the descriptor's `end_use` drives
    /// end-use-keyed dwelling machinery (invariant checks, dispatch
    /// fan-out, output aggregation); this builder lets a test exercise that
    /// machinery without a real equipment of that type.
    fn with_end_use(mut self, end_use: EndUse) -> Self {
        self.descriptor.end_use = end_use;
        self
    }

    /// Publish a core-output SOC with the matching HAS_SOC capability,
    /// mirroring the real storage equipment the fixture stands in for (every
    /// real Battery/EV publishes SOC at every step, and the dwelling's
    /// soc_bounds monitor fails loudly on an absent SOC for that
    /// population), so a fixture isolating a different gate stays green
    /// there.
    fn with_published_soc(mut self, soc: f64) -> Self {
        self.descriptor.core_capabilities |= CoreCapabilities::HAS_SOC;
        self.core_output.state.soc =
            Some(Soc::try_from(soc).expect("fixture SOC must be within [0, 1]"));
        self
    }
}

impl Equipment for IdentityFixtureEquipment {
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
        if self.sabotage_setter {
            // Deliberately broken body: writes nothing, reports success.
            // `add_equipment`'s postcondition must reject the registration.
            let _ = id;
            return Ok(());
        }
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[hares_types::PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, _: &EquipmentConfig, _: &EnvironmentState) -> Result<(), HaresError> {
        self.telemetry.insert("fixture", 0.0);
        Ok(())
    }

    fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
        OperatingMode::Off
    }

    fn step(
        &mut self,
        _: &EnvironmentState,
        _: StdDuration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        if let Some(zone) = self.thermal_port_zone {
            // InternalGain, not HvacHeating: the fixture is not HVAC equipment
            // and reports no thermal_output_w, so an HVAC-category deposit
            // would trip the (now unconditional) HVAC thermal consistency
            // check (a non-HVAC deposit is what it is).
            ports.accumulate(&hares_types::PortContribution::Thermal {
                zone,
                sensible_gain_w: 100.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: hares_types::ThermalCategory::InternalGain,
            })?;
        }
        if let Some(zone) = self.humidity_port_zone {
            ports.accumulate(&hares_types::PortContribution::Humidity {
                zone,
                moisture_mass_flow_kg_s: 1.0e-4,
                paired_latent_gain_w: 0.0,
            })?;
        }
        if self.electric_load_kw > 0.0 {
            ports.accumulate(&hares_types::PortContribution::Electrical {
                active_power_w: self.electric_load_kw * 1000.0,
                reactive_power_var: 0.0,
                bus_id: self.electrical_bus,
                switchover_unserved_w: 0.0,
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

    fn load_state(&mut self, _: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn apply_signal(&mut self, _: &hares_types::ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }
}

/// The observable name→id mapping of a dwelling's equipment vector.
fn id_map(dwelling: &Dwelling) -> BTreeMap<String, u32> {
    dwelling
        .equipment()
        .iter()
        .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id.0))
        .collect()
}

/// Every equipment in a dwelling built through the real assembly path has a
/// distinct, non-zero id — the direct pin of the root-cause fix at entrance
/// 1 (assembly), complementing the `equipment_core` cardinality gate above.
#[test]
fn assembly_equipment_ids_are_distinct_and_nonzero() {
    let dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let map = id_map(&dwelling);
    assert!(
        map.len() > 1,
        "fixture must assemble multiple equipment, got {}",
        map.len()
    );
    assert!(
        map.values().all(|id| *id != 0),
        "no equipment may carry the unassigned sentinel after assembly, got {map:?}"
    );
    let mut ids: Vec<u32> = map.values().copied().collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        map.len(),
        "every assembly-assigned id must be distinct, got {map:?}"
    );
}

/// Determinism: the same config built twice yields an identical name→id
/// mapping. The mapping is asserted, never contiguity: an explicit id above
/// the counter leaves gaps.
#[test]
fn same_config_builds_identical_name_to_id_mapping() {
    let first = id_map(&build_fixture_dwelling(&fixture_dir(), true, None));
    let second = id_map(&build_fixture_dwelling(&fixture_dir(), true, None));
    assert_eq!(
        first, second,
        "the assembly id assignment must be deterministic from spec order"
    );
}

/// Entrance 2 auto-assignment: equipment joining through `add_equipment`
/// with the unassigned sentinel receives the dwelling's next never-reused
/// id; an explicit unique id survives, collision-checked; the counter
/// sequence holds across explicit-then-auto adds; and removal never
/// reissues an id.
#[test]
fn add_equipment_assigns_never_reused_ids_across_both_entrances() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let assembly_max = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().id.0)
        .max()
        .expect("fixture has equipment");

    // Explicit id past the assembly range: accepted, counter advances past it.
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "FixtureExplicit",
            assembly_max + 1,
        )))
        .expect("explicit non-colliding id must be accepted");
    assert_eq!(
        id_map(&dwelling)["FixtureExplicit"],
        assembly_max + 1,
        "an explicit unique id must survive registration"
    );

    // The next id-less add takes the counter's value — past the explicit id,
    // never colliding with anything already in the vector.
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new("FixtureAuto1", 0)))
        .expect("unassigned equipment must be auto-assigned");
    assert_eq!(
        id_map(&dwelling)["FixtureAuto1"],
        assembly_max + 2,
        "the counter must advance past the explicit id: next auto id = {}",
        assembly_max + 2
    );

    // Removal frees no ids: the next id-less add never reissues a removed id.
    dwelling
        .remove_equipment("FixtureAuto1")
        .expect("remove fixture");
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new("FixtureAuto2", 0)))
        .expect("unassigned equipment must be auto-assigned");
    assert_eq!(
        id_map(&dwelling)["FixtureAuto2"],
        assembly_max + 3,
        "the id counter is monotonic — a removed id must never be reissued"
    );

    // The whole vector — both entrances — stays unique and non-zero.
    let map = id_map(&dwelling);
    assert!(map.values().all(|id| *id != 0), "got {map:?}");
    let mut ids: Vec<u32> = map.values().copied().collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), map.len(), "ids must stay unique, got {map:?}");
}

/// An explicit id colliding with equipment already in the dwelling is
/// rejected, naming both — never silently collapsing the maps.
#[test]
fn add_equipment_rejects_explicit_id_collision_with_existing_equipment() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let (existing_name, existing_id) = dwelling
        .equipment()
        .iter()
        .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id.0))
        .next()
        .expect("fixture has equipment");

    let err = dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "FixtureCollision",
            existing_id,
        )))
        .expect_err("a colliding explicit id must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("FixtureCollision") && msg.contains(&existing_name),
        "the collision error must name both equipment, got: {msg}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureCollision"),
        "the rejected equipment must not join the vector"
    );
}

/// The entrance-2 postcondition: an equipment whose `set_equipment_id`
/// body writes nothing cannot join the vector — the write's landing is
/// verified, not assumed. This is the arm that would catch a silently
/// no-op `Equipment` implementation.
#[test]
fn add_equipment_rejects_equipment_whose_identity_write_does_not_land() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let err = dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureSabotage", 0).with_sabotaged_setter(),
        ))
        .expect_err("a no-op identity write must fail registration");
    let msg = err.to_string();
    assert!(
        msg.contains("FixtureSabotage"),
        "the error must name the equipment, got: {msg}"
    );
    assert!(
        msg.contains("set_equipment_id"),
        "the error must point at the setter implementation, got: {msg}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureSabotage"),
        "the rejected equipment must not join the vector"
    );
}

/// A hand-built Dehumidifier spec (minimal typed config carrying the zone
/// init requires plus an explicit id) going through the blueprint entrance.
fn dehumidifier_spec(instance: &str, equipment_id: u32) -> hares_input::EquipmentSpec {
    let config: hares_equipment::DehumidifierConfig =
        serde_json::from_value(serde_json::json!({ "equipment_id": equipment_id, "zone_id": 1 }))
            .expect("minimal DehumidifierConfig");
    let typed =
        EquipmentConfig::from_typed(instance.to_string(), "Dehumidifier".to_string(), config)
            .expect("typed config");
    hares_input::EquipmentSpec {
        distribution_system_idref: None,
        name: "Dehumidifier".to_string(),
        instance_name: Some(instance.to_string()),
        fuel_type: FuelType::Electric,
        parameters: serde_json::Map::new(),
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: Some(typed),
        system_id: None,
        related_hvac_idref: None,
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

/// Entrance 1 rejects duplicate explicit ids, naming both equipment — the
/// validation the pre-fix assembly never performed (it checked name
/// uniqueness only).
#[test]
fn assembly_rejects_duplicate_explicit_equipment_ids() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let config = dwelling_config(&hpxml, sim_config(Duration::hours(1), None, 0), None);
    let mut blueprint =
        hares_core::dwelling::DwellingBlueprintBuilder::from_config(config).expect("blueprint");
    blueprint
        .add_equipment_spec(dehumidifier_spec("Humid Fighter A", 5000))
        .expect("add spec");
    blueprint
        .add_equipment_spec(dehumidifier_spec("Humid Fighter B", 5000))
        .expect("add spec");
    let err = blueprint
        .build()
        .err()
        .expect("duplicate explicit ids must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("Dehumidifier #1") && msg.contains("Dehumidifier #2"),
        "the duplicate-id error must name both equipment (the assembly name \
         pass numbers same-class instances), got: {msg}"
    );
    assert!(
        msg.contains("duplicate equipment id"),
        "the error must name the violation, got: {msg}"
    );
}

/// An explicit `equipment_id: 0` means "unassigned" and never survives into
/// a dwelling's equipment vector — assembly rejects it loudly.
#[test]
fn assembly_rejects_unassigned_equipment_id_zero() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let config = dwelling_config(&hpxml, sim_config(Duration::hours(1), None, 0), None);
    let mut blueprint =
        hares_core::dwelling::DwellingBlueprintBuilder::from_config(config).expect("blueprint");
    blueprint
        .add_equipment_spec(dehumidifier_spec("Humid Fighter Zero", 0))
        .expect("add spec");
    let err = blueprint
        .build()
        .err()
        .expect("an explicit unassigned id must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("unassigned"),
        "the error must name the unassigned sentinel, got: {msg}"
    );
    // The four-way diagnostic: an EXPLICIT 0 is its own case — the error
    // must say the channel delivered the sentinel and tell the user to
    // remove the field, not claim the channel delivered nothing (which
    // would misdirect toward hunting for a missing write instead of
    // deleting the explicit zero).
    assert!(
        msg.contains("sentinel") && msg.contains("remove the field"),
        "an explicit equipment_id 0 must be diagnosed as the delivered \
         sentinel (not as a missing delivery), got: {msg}"
    );
    assert!(
        !msg.contains("did not deliver one"),
        "the explicit-zero diagnosis must not use the absent-case text, \
         got: {msg}"
    );
}

/// `equipment_id` is reserved against user overrides: appearing in any of
/// the three override sources (the `all` and `*` wildcards, or a named
/// equipment override) is a hard, typed error naming the source.
#[test]
fn equipment_id_in_overrides_is_rejected_from_every_override_source() {
    let sources = [
        ("all", serde_json::json!({ "all": { "equipment_id": 3 } })),
        ("*", serde_json::json!({ "*": { "equipment_id": 3 } })),
        ("EV", serde_json::json!({ "EV": { "equipment_id": 3 } })),
    ];
    for (source, overrides) in sources {
        let (config, _tmp) = fixture_dwelling_config(&fixture_dir(), true, Some(overrides));
        let err = Dwelling::from_config(config)
            .err()
            .expect("the reserved-key override must fail the build");
        let msg = err.to_string();
        assert!(
            msg.contains("equipment_id"),
            "'{source}' override: the error must name the reserved field, got: {msg}"
        );
        assert!(
            msg.contains(source),
            "'{source}' override: the error must name the override source, got: {msg}"
        );
    }
}

/// Checkpoint round-trip: save → rebuild from the same config → restore →
/// step — the id-keyed core-output map still addresses every equipment
/// individually and the name→id mapping is unchanged. The ids are
/// deterministic from spec order, so the rebuilt dwelling re-derives the
/// same ids the checkpointed state was written under.
#[test]
fn checkpoint_round_trip_preserves_equipment_identity() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    for _ in 0..2 {
        dwelling.step().expect("pre-save steps succeed");
    }
    let pre_save_map = id_map(&dwelling);
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");

    let mut restored = build_fixture_dwelling(&fixture_dir(), true, None);
    restored.load_checkpoint(checkpoint).expect("restore");
    assert_eq!(
        id_map(&restored),
        pre_save_map,
        "the rebuilt dwelling must re-derive the same name→id mapping the checkpoint was written under"
    );
    restored.step().expect("first post-restore step succeeds");
    assert_eq!(
        restored.latest_env().equipment_core.len(),
        restored.equipment().len(),
        "after the round-trip, equipment_core must still hold one entry per equipment — ids and actor bindings survive the restore"
    );
}

/// Injects a battery (13.5 kWh / 5 kW, the resolve_der reference shape) into
/// the fixture's `<Systems>` element so the dwelling auto-registers its
/// BatteryManagementActor.
fn inject_battery(hpxml: &str) -> String {
    let battery = concat!(
        "<Batteries>",
        "<Battery>",
        "<SystemIdentifier id=\"Battery\"/>",
        "<RatedPowerOutput>5000</RatedPowerOutput>",
        "<NominalCapacity><Units>kWh</Units><Value>13.5</Value></NominalCapacity>",
        "</Battery>",
        "</Batteries>"
    );
    let marker = "</Systems>";
    assert!(hpxml.contains(marker), "fixture must contain </Systems>");
    hpxml.replacen(marker, &format!("{battery}{marker}"), 1)
}

/// The RCA's second misbound observation actor: the auto-registered BMS
/// reads its battery's SOC through the id-keyed `equipment_core` map. Under
/// the identity collapse it read whichever equipment was inserted last (no
/// SOC) and its `soc` telemetry channel never left the 0.0 init sentinel
/// (`idle:no_soc`, never dispatching). Through real assembly with a battery
/// injected, the channel must report the battery's real SOC.
#[test]
fn bms_actor_observes_its_own_battery_through_real_assembly() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("home.xml");
    let hpxml = tmp.path().join("fixture_battery.xml");
    std::fs::write(&hpxml, inject_battery(&src)).expect("write battery-injected HPXML");

    let csv_path = tmp.path().join("battery_observation.csv");
    // Self-consumption BMS mode (the battery's default is Manual, which
    // seeds no actor): the override reaches the typed config through the
    // named-equipment override channel, the same path the Python API uses.
    let bms_mode = serde_json::json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});
    let overrides = serde_json::json!({
        "Battery": { "bms_mode": bms_mode.to_string() }
    });
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_for(&fixture_dir())),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::days(2), Some(csv_path.clone()), 5),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    SimulationEngine::new().run(config).expect("engine.run");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let soc_col = header
        .iter()
        .position(|c| *c == "actor:BatteryManagementActor:Battery:soc")
        .unwrap_or_else(|| panic!("BMS soc column missing; header: {header:?}"));
    let max_observed_soc = contents
        .lines()
        .skip(1)
        .filter_map(|l| l.split(',').nth(soc_col))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .fold(0.0_f64, f64::max);
    assert!(
        max_observed_soc > 0.1,
        "the BMS must observe its own battery's SOC (default initial SOC 0.5) — \
         a channel pinned at the 0.0 init sentinel means the BMS is reading the \
         wrong equipment's core output again, got max soc = {max_observed_soc}"
    );
}

/// The range-anxiety override's raise side through real assembly: with a
/// genuinely low pack and a strategy whose own target sits *below* the
/// anxiety band (Immediate 0.1), the override must raise the dispatched
/// target to the band before each departure — observable as zero cancelled
/// trips and a pack peak well above the configured 0.1 target. Without the
/// raise, the pack would sit at 0.1 and every ~9.8 kWh trip would cancel.
#[test]
fn low_target_strategy_pack_is_raised_to_the_anxiety_band_before_departure() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("ev_low_target_14day.csv");

    let low_target = serde_json::json!({"Immediate": { "target_soc": 0.1 }});
    let overrides = serde_json::json!({
        "EV": { "charging_strategy": low_target.to_string() }
    });
    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(14), Some(csv_path.clone()), 5),
        Some(overrides),
    );
    SimulationEngine::new()
        .run(config)
        .expect("engine.run should succeed");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let soc_col = header
        .iter()
        .position(|c| *c == "EV SOC (-)")
        .unwrap_or_else(|| panic!("EV SOC column missing; header: {header:?}"));
    let cancelled_col = header
        .iter()
        .position(|c| *c == "actor:EvDriver:EV:drive_cancelled")
        .expect("drive_cancelled column");
    let mut max_soc = 0.0_f64;
    let mut cancelled_max = 0.0_f64;
    for line in contents.lines().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        if let Ok(soc) = fields[soc_col].trim().parse::<f64>() {
            max_soc = max_soc.max(soc);
        }
        if let Ok(c) = fields[cancelled_col].trim().parse::<f64>() {
            cancelled_max = cancelled_max.max(c);
        }
    }
    assert_eq!(
        cancelled_max, 0.0,
        "the anxiety band (trip + reserve) covers every trip by construction — \
         no departure may be cancelled when the override raises the pack to it"
    );
    assert!(
        max_soc > 0.15,
        "the override must raise the pack above the configured 0.1 target \
         toward the anxiety band (~0.22); peak SOC was {max_soc}"
    );
}

/// Behavioral breadth: the Nightly contract holds on a second fixture with
/// a different equipment mix — the mechanism is fixture-independent.
#[test]
fn nightly_strategy_keeps_ev_charged_on_a_second_fixture() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(second_fixture_dir().join("home.xml")).expect("home.xml");
    let hpxml = tmp.path().join("second_fixture_ev.xml");
    std::fs::write(&hpxml, inject_ev(&src)).expect("write injected HPXML");
    let csv_path = tmp.path().join("ev_nightly_45day_second_fixture.csv");

    let nightly = serde_json::json!({"Nightly": {
        "off_peak_start_hour": 22.0,
        "off_peak_end_hour": 6.0,
        "target_soc": 0.90,
    }});
    let overrides = serde_json::json!({
        "EV": { "charging_strategy": nightly.to_string() }
    });
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(
            second_fixture_dir().join("in.schedules.csv"),
        )),
        weather: WeatherInput::Path(weather_for(&second_fixture_dir())),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::days(45), Some(csv_path.clone()), 5),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    SimulationEngine::new()
        .run(config)
        .expect("engine.run should succeed");

    let (charge_days, cancelled_max) = summarize_ev_run(&csv_path);
    assert!(
        charge_days >= 30,
        "Nightly(22:00-06:00, target 0.90) must top the pack up on most of 45 \
         days on the second fixture too, got {charge_days} charge-days"
    );
    assert_eq!(
        cancelled_max, 0.0,
        "no trip should be cancelled with a nightly-topped pack on the second \
         fixture, drive_cancelled peaked at {cancelled_max}"
    );
}

/// Checkpoint restore is identity-keyed, not positional: a spec reorder
/// between save and restore changes the order-derived equipment ids, and
/// the restore must reject the mismatch with a typed error naming the
/// equipment and both ids — never silently load one equipment's state into
/// another. Built through real paths on both sides (blueprint → assembly →
/// step → save; reordered blueprint → assembly → restore).
#[test]
fn checkpoint_restore_rejects_spec_reorder_with_named_error() {
    let (config, _tmp) = fixture_dwelling_config(&fixture_dir(), true, None);

    let mut dwelling_a = hares_core::dwelling::DwellingBlueprint::from_config(config.clone())
        .expect("blueprint A")
        .build()
        .expect("build dwelling A");
    for _ in 0..2 {
        dwelling_a.step().expect("pre-save steps succeed");
    }
    let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");

    // Same config, same equipment set, reordered: the first equipment is
    // removed and re-added last, so the id-injection pass assigns ids from
    // spec order and every equipment's id shifts (the mutators are the
    // builder's, the blueprints are immutable).
    let mut builder_b =
        hares_core::dwelling::DwellingBlueprintBuilder::from_config(config).expect("blueprint B");
    let mut names = builder_b.equipment_names();
    let first_name = names.remove(0).to_string();
    let first_spec = builder_b
        .remove_equipment(&first_name)
        .expect("the first equipment removes");
    builder_b
        .add_equipment_spec(first_spec)
        .expect("the first equipment re-adds last");
    let mut dwelling_b = builder_b.build().expect("build dwelling B");

    let err = dwelling_b
        .load_checkpoint(checkpoint)
        .expect_err("a reordered equipment set must fail the restore");
    let msg = err.to_string();
    assert!(
        msg.contains("equipment id mismatch"),
        "the rejection must name the id-mismatch violation, got: {msg}"
    );
    assert!(
        msg.contains("order changed between save and restore"),
        "the rejection must state the cause (reorder), got: {msg}"
    );
}

/// Equipment added after construction gains port-slot coverage for its
/// declared ports while no step has run: the fixture declares (and step-writes)
/// a thermal port for an environment zone the assembly table never
/// allocated (a real env zone with no equipment declarant, so the thermal
/// solver's wiring knows it) — before the fix, the table was never rebuilt
/// after construction, so the first stepped contribution failed with
/// "undeclared thermal zone"; after it, the step succeeds and the
/// accumulator exists.
#[test]
fn added_equipment_gains_port_slot_coverage_before_first_step() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    let zone = dwelling
        .latest_env()
        .zones
        .iter()
        .map(|z| z.id)
        .find(|z| !dwelling.ports.thermal.iter().any(|t| t.zone == *z))
        .expect(
            "fixture must have an env zone with no thermal declarant \
                 (the coverage gap this test pins)",
        );
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureThermal", 0).with_thermal_port(zone),
        ))
        .expect("add equipment before the first step");
    assert!(
        dwelling.ports.thermal.iter().any(|t| t.zone == zone),
        "the pre-step refresh must rebuild the slot table so the added \
         equipment's declared zone {zone:?} has an accumulator"
    );
    dwelling.step().expect(
        "the fixture's thermal contribution must land, not fail as an \
                 undeclared zone",
    );
}

/// A declared zone that does not exist in the environment model is rejected
/// at the entrance at any time — the thermal solver's wiring is built from
/// env zones, so a contribution to an unknown zone would be silently
/// dropped (a debug-build assert catches it; release builds drop it
/// quietly). Mirrors the assembly boundary's `validate_equipment_zones`.
#[test]
fn add_equipment_rejects_unknown_zone_declaration() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let err = dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureUnknownZone", 0)
                .with_thermal_port(hares_types::ZoneId(99)),
        ))
        .expect_err("a declaration for a non-env zone must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("does not exist in the environment model"),
        "the rejection must name the unknown-zone violation, got: {msg}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureUnknownZone"),
        "the rejected equipment must not join the vector"
    );
}

/// Mid-run equipment changes keep the output columns aligned: the
/// per-equipment column map is positional, and `record_step` zips it with
/// the live equipment vector. Before the fix, a mid-run removal left the
/// map desynced (it was rebuilt only while no rows had been recorded), so
/// every surviving equipment after the removed position had its values
/// written into the *predecessor's* columns — silently misattributed
/// output. After a mid-run removal the removed equipment's columns go
/// quiet and a constant-load survivor (MELs, ~90 W always-on plug load)
/// keeps reporting its own energy in its own column.
#[test]
fn midrun_equipment_removal_keeps_output_columns_aligned() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("midrun_removal.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 1),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Day 1 with the full equipment set (rows get recorded).
    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    // Remove an equipment that sits EARLY in the vector, so every later
    // position shifts — the exact desync face.
    dwelling
        .remove_equipment("Clothes Washer")
        .expect("remove Clothes Washer mid-run");
    // Day 2 with the shifted vector; `simulate` runs the remaining horizon
    // and flushes/closes the output recorder.
    dwelling.simulate().expect("day-2 simulate");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let mels_col = header
        .iter()
        .position(|c| *c == "MELs Electric Power (kW)")
        .unwrap_or_else(|| panic!("MELs column missing; header: {header:?}"));
    let washer_col = header
        .iter()
        .position(|c| *c == "Clothes Washer Electric Power (kW)")
        .expect("Clothes Washer column");

    let mut mels_day2_kwh = 0.0;
    let mut washer_day2_kwh = 0.0;
    for (i, line) in contents.lines().skip(1).enumerate() {
        if i < 96 {
            continue; // day 2 only
        }
        let fields: Vec<&str> = line.split(',').collect();
        mels_day2_kwh += fields[mels_col].trim().parse::<f64>().unwrap_or(0.0) * 0.25;
        washer_day2_kwh += fields[washer_col].trim().parse::<f64>().unwrap_or(0.0) * 0.25;
    }
    assert_eq!(
        washer_day2_kwh, 0.0,
        "the removed equipment's columns must go quiet after the removal — \
         nonzero values there mean another equipment's output is being written \
         into them (positional column-map desync)"
    );
    assert!(
        mels_day2_kwh > 1.0,
        "the always-on MELs plug load (~90 W → ≈2 kWh/day) must keep reporting \
         its own energy in its own column after the removal — a collapsed or \
         misattributed value means the column map desynced; got {mels_day2_kwh} kWh"
    );
}

/// A mid-run equipment add with output recording active must not demand
/// columns the frozen schema never allocated: the added equipment gets an
/// empty column map (its values read as missing — the documented contract),
/// the dwelling keeps stepping, and the schema-known equipment keep their
/// own columns. Before the `in_schema` predicate, the row plan's equipment
/// column bindings demanded every applicable column for EVERY equipment and
/// panicked in debug builds the moment a post-recording add re-derived the
/// map — the CI python-test failure this pins (add_ev mid-simulation).
#[test]
fn midrun_equipment_add_with_recording_gets_empty_map_not_panic() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("midrun_add.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 1),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Day 1 with the full set (rows get recorded; the schema freezes).
    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    // Add equipment mid-run, with output recording active — the exact
    // `add_ev` mid-simulation flow. Its declarations are electrical-only
    // (the default fixture carries no ports beyond that), so the post-step
    // guard passes; the column-map re-derivation must not demand columns.
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new("FixtureLate", 0)))
        .expect("mid-run add with recording active must succeed");
    // Day 2 must run to completion — no panic, no failed step.
    dwelling.simulate().expect("day-2 simulate");

    // And the added equipment reads as missing values, never misattributed:
    // its own column would not exist, so assert the observable contract —
    // the run completed and the constant MELs survivor still reports its
    // own energy in its own column on day 2.
    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let mels_col = header
        .iter()
        .position(|c| *c == "MELs Electric Power (kW)")
        .unwrap_or_else(|| panic!("MELs column missing; header: {header:?}"));
    let mels_day2_energy_j: f64 = contents
        .lines()
        .skip(1 + 96)
        .filter_map(|l| l.split(',').nth(mels_col))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .map(|kw| kw * 0.25 * 3.6e6)
        .sum();
    assert!(
        mels_day2_energy_j > 3.6e6,
        "the always-on MELs load must keep reporting its own energy after the \
         mid-run add; got {mels_day2_energy_j} J"
    );
    assert!(
        !header.iter().any(|c| c.starts_with("FixtureLate")),
        "the frozen schema must not grow columns for the mid-run add"
    );
}

/// The same mid-run add as
/// `midrun_equipment_add_with_recording_gets_empty_map_not_panic`, but at
/// verbosity 7 where the global "HVAC Duct Losses (W)" column exists. The
/// column-map builder scopes the `expected` predicate to schema-known
/// equipment, so the added equipment's map is empty except for the
/// duct-losses aggregate, which resolves for any equipment when the schema
/// carries it. A mid-run add at verbosity >= 5 must record the next step
/// without panicking.
#[test]
fn midrun_equipment_add_with_recording_at_high_verbosity_does_not_panic() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("midrun_add_v7.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 7),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new("FixtureLate", 0)))
        .expect("mid-run add with recording active must succeed");
    dwelling.simulate().expect("day-2 simulate");
}

/// The same mid-run add, but the added equipment's TYPED END USE matches
/// the HVAC column family (`with_end_use(HVAC_HEATING)`, the descriptor's
/// declaration, the retired name-string classifier's replacement), so the
/// type-gated verbosity-7 columns (`fan_power`, `runtime_fraction`, and for
/// the heat-pump-heater and cooling families `defrost_state`, `er_power`,
/// `shr`, `latent_gains`) would apply to a schema-known instance. Those
/// columns resolve through the `in_schema` gate: a mid-run add after the
/// schema froze is schema-unknown, so it resolves no per-equipment columns
/// by design, and the established contract is missing values, never
/// misattributed ones. The global `HVAC Duct Losses (W)` aggregate is the
/// one column such equipment still resolves (it accumulates every
/// equipment's contribution), pinned by the sibling test above.
#[test]
fn midrun_add_of_hvac_end_use_equipment_at_high_verbosity_does_not_panic() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("midrun_add_hvac_v7.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 7),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureLate", 0)
                .with_end_use(hares_types::EndUse::HVAC_HEATING),
        ))
        .expect("mid-run add with recording active must succeed");
    dwelling.simulate().expect("day-2 simulate");
}

/// A mid-run equipment remove must keep the EndUse aggregate columns
/// attributed correctly. `end_use_aggregate_indices` is positional —
/// record_step zips it against the live equipment vector — so a remove
/// that shifts the vector without re-deriving the map silently writes
/// each surviving equipment's power into its removed neighbour's end-use
/// aggregate (the same positional-desync class the frozen-branch
/// re-derivation exists to prevent for the per-equipment and actor
/// maps). After the remove, every end-use aggregate column must equal the
/// sum of its surviving members' per-equipment electric-power columns,
/// step for step.
#[test]
fn end_use_aggregates_match_per_equipment_columns_after_midrun_remove() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("end_use_desync.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 1),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Pick the remove victim so the shift crosses at least one end-use
    // boundary: the first equipment whose successor belongs to a different
    // end-use. Removing it shifts every later equipment one slot down, into
    // end-use aggregate slots that are not theirs. The end uses are the
    // descriptors' typed declarations.
    let names: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let end_uses: Vec<hares_types::EndUse> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().end_use.clone())
        .collect();
    let victim = end_uses
        .windows(2)
        .position(|pair| pair[0] != pair[1])
        .map(|i| names[i].clone())
        .expect("fixture must contain two adjacent equipment of different end-uses");

    // Day 1 with the full set (rows get recorded; the schema freezes).
    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    dwelling
        .remove_equipment(&victim)
        .expect("mid-run remove must succeed");
    dwelling.simulate().expect("day-2 simulate");

    // Group the surviving equipment by end-use and check every aggregate
    // column against the sum of its members' own columns, step for step.
    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let mut lines = contents.lines();
    let header: Vec<&str> = lines.next().expect("header").split(',').collect();
    let day2: Vec<Vec<f64>> = lines
        .skip(96)
        .map(|l| {
            l.split(',')
                .map(|v| v.trim().parse::<f64>().unwrap_or(f64::NAN))
                .collect()
        })
        .collect();
    assert!(
        day2.len() >= 95,
        "day 2 must have recorded ~96 rows, got {}",
        day2.len()
    );

    let col = |name: &str| {
        header
            .iter()
            .position(|c| *c == name)
            .unwrap_or_else(|| panic!("column '{name}' missing; header: {header:?}"))
    };
    use std::collections::HashMap;
    let mut by_end_use: HashMap<hares_types::EndUse, Vec<&str>> = HashMap::new();
    for (name, end_use) in names.iter().zip(&end_uses) {
        if name != &victim {
            by_end_use.entry(end_use.clone()).or_default().push(name);
        }
    }
    for (end_use, members) in &by_end_use {
        let agg_name = hares_output::end_use_electric_power_column(end_use);
        // The frozen schema emits aggregates for the end-uses present at
        // freeze time; a survivor's end-use was present then too (only
        // equipment was removed), so the column must exist.
        let agg_idx = col(&agg_name);
        let member_idx: Vec<usize> = members
            .iter()
            .map(|name| col(&format!("{name} Electric Power (kW)")))
            .collect();
        for (step, row) in day2.iter().enumerate() {
            let agg = row[agg_idx];
            let sum: f64 = member_idx.iter().map(|&i| row[i]).sum();
            assert!(
                (agg - sum).abs() < 1e-6,
                "end-use aggregate '{agg_name}' desynced from its members on \
                 day-2 step {step}: aggregate = {agg}, member sum = {sum} \
                 (members: {members:?}) — the positional aggregate map was \
                 not re-derived after the mid-run remove of '{victim}'"
            );
        }
    }
}

/// The aggregate map's mid-run **add** face: `end_use_aggregate_indices` is
/// positional and `record_step` zips it against the live equipment vector,
/// so an equipment added mid-run was silently TRUNCATED out of the
/// end-use aggregates (its energy vanished from them) before the
/// re-derivation. A live 0.5 kW OTHER fixture joining after a recorded day
/// must raise its end-use aggregate by exactly its load, step for step —
/// the add-side twin of the remove test above.
#[test]
fn midrun_added_equipment_contributes_to_its_end_use_aggregate() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_fixture_hpxml(tmp.path());
    let csv_path = tmp.path().join("end_use_add.csv");

    let config = dwelling_config(
        &hpxml,
        sim_config(Duration::days(2), Some(csv_path.clone()), 1),
        None,
    );
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Day 1 with the fixture's set (rows recorded; the schema freezes).
    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }
    let other_members: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::OTHER)
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    assert!(
        !other_members.is_empty(),
        "precondition: the fixture must carry OTHER end-use equipment"
    );

    // The live OTHER fixture joins mid-run: schema-unknown (no per-equipment
    // column of its own), but its 0.5 kW must reach the end-use aggregate.
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureAgg", 0).with_electric_load(0.5),
        ))
        .expect("mid-run add must succeed");
    dwelling.simulate().expect("day-2 simulate");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let mut lines = contents.lines();
    let header: Vec<&str> = lines.next().expect("header").split(',').collect();
    let day2: Vec<Vec<f64>> = lines
        .skip(96)
        .map(|l| {
            l.split(',')
                .map(|v| v.trim().parse::<f64>().unwrap_or(f64::NAN))
                .collect()
        })
        .collect();
    assert!(
        day2.len() >= 95,
        "day 2 must have recorded ~96 rows, got {}",
        day2.len()
    );

    let col = |name: &str| {
        header
            .iter()
            .position(|c| *c == name)
            .unwrap_or_else(|| panic!("column '{name}' missing; header: {header:?}"))
    };
    let agg_idx = col("Other End Use Electric Power (kW)");
    let member_idx: Vec<usize> = other_members
        .iter()
        .map(|name| col(&format!("{name} Electric Power (kW)")))
        .collect();
    for (step, row) in day2.iter().enumerate() {
        let agg = row[agg_idx];
        let sum: f64 = member_idx.iter().map(|&i| row[i]).sum();
        assert!(
            (agg - sum - 0.5).abs() < 1e-6,
            "the mid-run-added fixture's 0.5 kW is missing from the OTHER \
             end-use aggregate on day-2 step {step}: aggregate = {agg}, \
             day-1 member sum = {sum} — the positional aggregate map \
             truncated the added equipment out of the aggregates"
        );
    }
}

/// Once stepping has begun, an environmental zone the live table never
/// carried may still be added by a joining humidifier or HVAC unit: the
/// roster appends its thermal (and humidity) accumulator monotonically,
/// preserving every existing accumulator in place, and subsequent steps
/// accumulate its contributions instead of failing on an orphaned port.
#[test]
fn add_equipment_after_stepping_extends_thermal_port_slot() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    dwelling.step().expect("first step succeeds");
    // A real env zone the live table never allocated (no declarant at
    // assembly): valid for the environment and now appendable post-step.
    let zone = dwelling
        .latest_env()
        .zones
        .iter()
        .map(|z| z.id)
        .find(|z| !dwelling.ports.thermal.iter().any(|t| t.zone == *z))
        .expect("fixture must have an env zone with no thermal declarant");
    let existing_thermal = dwelling.ports.thermal.clone();
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureLateThermal", 0).with_thermal_port(zone),
        ))
        .expect("a post-step add with a valid new thermal zone extends the live table");
    assert_eq!(
        dwelling.ports.thermal[..existing_thermal.len()],
        existing_thermal[..],
        "existing thermal accumulators keep their order and values"
    );
    assert_eq!(
        dwelling.ports.thermal.len(),
        existing_thermal.len() + 1,
        "exactly the new zone accumulator is appended"
    );
    assert_eq!(
        dwelling.ports.thermal.last().expect("new accumulator").zone,
        zone
    );
    dwelling
        .step()
        .expect("the joining equipment's thermal contribution accumulates on the next step");
}

/// A post-step add declaring a humidity port for an existing environmental
/// zone extends the live humidity accumulator table monotonically and its
/// moisture contribution accumulates on the next step.
#[test]
fn add_equipment_after_stepping_extends_humidity_port_slot() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    dwelling.step().expect("first step succeeds");
    let zone = dwelling
        .latest_env()
        .zones
        .iter()
        .map(|z| z.id)
        .find(|z| !dwelling.ports.humidity.iter().any(|h| h.zone == *z))
        .expect("fixture must have an env zone with no humidity declarant");
    let existing_humidity = dwelling.ports.humidity.clone();
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureLateHumidity", 0).with_humidity_port(zone),
        ))
        .expect("a post-step add with a valid new humidity zone extends the live table");
    assert_eq!(
        dwelling.ports.humidity[..existing_humidity.len()],
        existing_humidity[..],
        "existing humidity accumulators keep their order and values"
    );
    assert_eq!(dwelling.ports.humidity.len(), existing_humidity.len() + 1);
    assert_eq!(
        dwelling
            .ports
            .humidity
            .last()
            .expect("new accumulator")
            .zone,
        zone
    );
    dwelling
        .step()
        .expect("the joining equipment's humidity contribution accumulates on the next step");
}

/// A dynamic-ducted heating unit declares its humidity ports for the served
/// zone and the duct zone; joining after step 0 extends the live humidity
/// table with both and steps its moisture transport without an undeclared
/// humidity-zone error.
#[test]
fn post_step_dynamic_ducted_furnace_extends_humidity_ports() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), false, None);
    dwelling
        .remove_equipment_by_end_use(&[EndUse::HVAC_HEATING, EndUse::HVAC_COOLING])
        .expect("the fixture's own HVAC leaves before the dynamic furnace joins");
    dwelling.step().expect("first step succeeds");
    let env = dwelling.latest_env().clone();
    let duct_zone = env
        .zones
        .iter()
        .map(|z| z.id)
        .find(|z| *z != ZoneId(1))
        .expect("fixture carries an unconditioned duct zone besides zone 1");
    let config = EquipmentConfig::from_typed(
        "Dynamic Furnace".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            zone_id: Some(1),
            capacity_w: 8_000.0,
            eir: 1.0,
            fraction_load_served: Some(1.0),
            fan_power_w: Some(300.0),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ducts: DuctConfig {
                duct_zone_id: Some(duct_zone.0),
                duct_zone_type: Some("attic_vented".to_string()),
                duct_house_volume_m3: Some(500.0),
                duct_supply_leakage_frac: Some(0.05),
                duct_return_leakage_frac: Some(0.03),
                duct_supply_ua_w_k: Some(30.0),
                duct_return_ua_w_k: Some(12.0),
                duct_supply_area_m2: Some(20.0),
                duct_return_area_m2: Some(10.0),
                duct_supply_r_m2_k_w: Some(1.0),
                duct_return_r_m2_k_w: Some(1.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the dynamic ducted furnace config builds");
    let mut furnace = EquipmentRegistry::new()
        .create("Electric Furnace", config.clone())
        .expect("the dynamic ducted furnace creates");
    furnace
        .init(&config, dwelling.latest_env())
        .expect("the dynamic ducted furnace initializes");
    let humidity_declared: HashSet<ZoneId> = furnace
        .ports()
        .iter()
        .filter(|p| p.port_type == hares_types::PortType::Humidity)
        .filter_map(|p| p.zone)
        .collect();
    assert!(
        humidity_declared.contains(&ZoneId(1)) && humidity_declared.contains(&duct_zone),
        "precondition: dynamic ducted heating declares humidity for the served and duct zones, got {humidity_declared:?}"
    );

    let existing_humidity = dwelling.ports.humidity.clone();
    let existing_thermal = dwelling.ports.thermal.clone();
    dwelling
        .add_equipment(furnace)
        .expect("the dynamic furnace joins after step 0, extending the live humidity table");
    assert_eq!(
        dwelling.ports.humidity[..existing_humidity.len()],
        existing_humidity[..],
        "existing humidity accumulators keep their order and values"
    );
    assert_eq!(
        dwelling.ports.thermal[..existing_thermal.len()],
        existing_thermal[..],
        "existing thermal accumulators keep their order and values"
    );
    let humidity_zones: HashSet<ZoneId> =
        dwelling.ports.humidity.iter().map(|acc| acc.zone).collect();
    assert!(
        humidity_zones.contains(&ZoneId(1)) && humidity_zones.contains(&duct_zone),
        "both dynamic duct humidity zones have accumulators, got {humidity_zones:?}"
    );
    dwelling.step().expect(
        "the dynamic furnace's humidity and thermal contributions accumulate on the next step",
    );
}

/// After step 0 an undeclared custom-domain port remains fail-closed: the
/// candidate is rejected with a descriptive error, does not join the
/// roster, and leaves the live port table untouched.
#[test]
fn add_equipment_after_stepping_rejects_undeclared_custom_domain() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    dwelling.step().expect("first step succeeds");
    let ports_before = dwelling.ports.clone();
    let names_before: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let err = dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureLateCustom", 0).with_custom_port(DomainId(99)),
        ))
        .expect_err("an undeclared custom domain must remain fail-closed after step 0");
    let message = err.to_string();
    assert!(
        message.contains("FixtureLateCustom")
            && message.contains("custom domain")
            && message.contains("DomainId(99)"),
        "the rejection names the equipment and the undeclared custom domain, got: {message}"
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
        dwelling.ports, ports_before,
        "the rejected custom declaration must leave the port table untouched"
    );
}

/// The frozen table's bus-id guard, the electrical sibling of the
/// undeclared-port test above: a post-step add whose electrical declaration
/// names a bus the table does not carry is rejected at the entrance, before
/// any step could deposit on a missing accumulator.
#[test]
fn add_equipment_after_stepping_rejects_undeclared_bus() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    dwelling.step().expect("first step succeeds");
    let err = dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureLateBus", 0)
                .with_electrical_bus(hares_types::BusId(1)),
        ))
        .expect_err("a post-step add on an undeclared bus must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("FixtureLateBus"),
        "the rejection must name the equipment, got: {msg}"
    );
    assert!(
        msg.contains("no accumulator in the dwelling's port-slot table"),
        "the rejection must name the orphaned declaration, got: {msg}"
    );
    assert!(
        msg.contains("electrical_bus=Some(BusId(1))"),
        "the rejection must name the undeclared bus, got: {msg}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureLateBus"),
        "the rejected equipment must not join the vector"
    );
}

// ===========================================================================
// The replacement entrance, actor-column attribution, checkpoint count
// ===========================================================================

// The remaining entrances and maps of the identity change that the tests
// above do not reach:
//
// - `Dwelling::replace_equipment` — the third equipment entrance
//   (Python-reachable via `py_dwelling.rs`), which gained the same identity
//   contract as `add_equipment`: auto-assignment, collision policy that
//   excludes the evictee, the landed-write postcondition, and registration
//   guarding. The `add_equipment` tests pin the shared
//   `assign_equipment_identity` helper's arms; these pin that the
//   replacement entrance actually routes through it and adds the
//   replacement-specific policy (the evictee's id leaves with it and is
//   transferable to the replacement).
// - The actor half of the mid-run output-column fix: removing equipment
//   evicts the actors targeting it, which shifts the actor vector exactly
//   like the equipment vector. The equipment-column test above pins that
//   map; the actor column map is re-derived by the same refresh and is
//   pinned here through the observable CSV columns.
// - The checkpoint count guard: the identity-keyed restore loop iterates the
//   *dwelling's* equipment, so a checkpoint with more equipment states than
//   the dwelling would silently drop the extras' state if the count check
//   did not fire first.

/// The replacement entrance assigns identity like `add_equipment`: an
/// unassigned replacement receives a fresh never-reused id, the evictee
/// leaves the vector, and the rebuilt identity maps keep every equipment
/// individually addressable.
#[test]
fn replace_equipment_assigns_a_fresh_id_and_keeps_equipment_addressable() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let ids_before: Vec<u32> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().id.0)
        .collect();
    let washer_id = id_map(&dwelling)["Clothes Washer"];

    let old = dwelling
        .replace_equipment(
            "Clothes Washer",
            Box::new(IdentityFixtureEquipment::new("FixtureSwapIn", 0)),
        )
        .expect("an unassigned replacement must be auto-assigned and accepted");
    assert_eq!(
        old.descriptor().name,
        "Clothes Washer",
        "the evictee must be returned to the caller"
    );

    let map = id_map(&dwelling);
    let new_id = map["FixtureSwapIn"];
    assert!(
        new_id != 0,
        "the unassigned sentinel must not survive the replacement entrance, got {map:?}"
    );
    assert_ne!(
        new_id, washer_id,
        "the never-reused id counter must not reissue the evictee's id"
    );
    assert!(
        !ids_before.contains(&new_id),
        "the auto-assigned id must be fresh — never held by any equipment this \
         dwelling has assembled or admitted, got {new_id} vs {ids_before:?}"
    );
    let mut ids: Vec<u32> = map.values().copied().collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        map.len(),
        "after the replacement every equipment must stay uniquely keyed, got {map:?}"
    );

    dwelling
        .step()
        .expect("the first post-replacement step must succeed");
    assert_eq!(
        dwelling.latest_env().equipment_core.len(),
        dwelling.equipment().len(),
        "after the replacement, equipment_core must hold one entry per equipment — \
         the rebuilt name→id map must address the replacement individually"
    );
}

/// The replacement entrance's collision policy: an explicit id colliding
/// with any *surviving* equipment is rejected naming both (the vector stays
/// untouched), while the evictee's own id is accepted — the ordinary
/// same-identity swap (e.g. a Python caller swapping an EV for an upgraded
/// EV). Replacing a missing name is an error.
#[test]
fn replace_equipment_rejects_collision_with_survivors_but_accepts_the_evictees_id() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let ev_id = id_map(&dwelling)["EV"];
    let washer_id = id_map(&dwelling)["Clothes Washer"];

    // A missing name is an error, not a silent append.
    let err = dwelling
        .replace_equipment(
            "Does Not Exist",
            Box::new(IdentityFixtureEquipment::new("FixtureGhost", 0)),
        )
        .map(|_| ())
        .expect_err("replacing a missing equipment must fail");
    assert!(
        err.to_string().contains("not found"),
        "the error must name the missing equipment, got: {err}"
    );

    // An explicit id colliding with a surviving equipment is rejected.
    let err = dwelling
        .replace_equipment(
            "Clothes Washer",
            Box::new(IdentityFixtureEquipment::new("FixtureCollide", ev_id)),
        )
        .map(|_| ())
        .expect_err("a replacement id colliding with a survivor must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate equipment id"),
        "the rejection must name the violation, got: {msg}"
    );
    assert!(
        msg.contains("FixtureCollide") && msg.contains("EV"),
        "the collision error must name both equipment, got: {msg}"
    );
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Clothes Washer"),
        "a rejected replacement must leave the original equipment in place"
    );

    // The evictee's own id leaves with it and is transferable to the
    // replacement — the same-identity swap must not spuriously collide.
    dwelling
        .replace_equipment(
            "Clothes Washer",
            Box::new(IdentityFixtureEquipment::new("FixtureSwap", washer_id)),
        )
        .expect("the evictee's own id must be acceptable for the replacement");
    assert_eq!(
        id_map(&dwelling)["FixtureSwap"],
        washer_id,
        "the evictee's id must land on the replacement"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Clothes Washer"),
        "the evictee must have left the vector"
    );
}

/// The replacement entrance registers the newcomer like any other equipment:
/// a guard-tracking type (EV is one of the two production flag-trackers,
/// with Battery) must report `is_initialized` after the swap. An unguarded
/// replacement would accept post-registration LUT/identity mutation through
/// the trait — the registration gap this entrance used to have.
#[test]
fn replace_equipment_marks_guard_tracking_replacements_initialized() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let ev_id = id_map(&dwelling)["EV"];

    let mut data = HashMap::new();
    data.insert(
        "equipment_id".to_string(),
        ConfigValue::Float(f64::from(ev_id)),
    );
    let config = EquipmentConfig::raw("EV".to_string(), "EV".to_string(), data);
    let new_ev = EquipmentRegistry::new()
        .create("EV", config)
        .unwrap_or_else(|e| panic!("registry must create the replacement EV: {e}"));
    assert!(
        !new_ev.is_initialized(),
        "precondition: a registry-constructed EV is not yet registration-guarded"
    );

    let old = dwelling
        .replace_equipment("EV", new_ev)
        .expect("the same-identity EV swap must be accepted");
    assert_eq!(old.descriptor().name, "EV");

    let replacement = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV")
        .expect("the replacement must be in the vector");
    assert_eq!(
        replacement.descriptor().id.0,
        ev_id,
        "the replacement must carry the transferred id"
    );
    assert!(
        replacement.is_initialized(),
        "the replacement must be registration-guarded on entry — an unguarded \
         EV accepts post-registration LUT/identity mutation through the trait"
    );
}

/// The actor half of the mid-run output-column alignment: removing equipment
/// evicts the actors targeting it, shifting the actor vector. The actor
/// column map is positional (`record_step` zips it with the live actor
/// vector), so a removal that shifts a surviving telemetry-bearing actor
/// would write that actor's values into the evicted actor's columns and leave
/// its own quiet — silently misattributed telemetry. After a mid-run removal
/// the evicted actor's columns must go quiet and the survivor must keep
/// reporting its own telemetry in its own column.
///
/// Both observation actors are provisioned (EV driver + BMS via the
/// SelfConsumption override) so whichever is evicted, the survivor has a live
/// soc channel. The *earlier* of the two equipment is removed, so the
/// survivor's actor always shifts position — the exact face of the desync.
#[test]
fn midrun_equipment_removal_keeps_actor_columns_attributed() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("home.xml");
    let hpxml = tmp.path().join("fixture_ev_battery.xml");
    std::fs::write(&hpxml, inject_battery(&inject_ev(&src))).expect("write injected HPXML");
    let csv_path = tmp.path().join("actor_columns_midrun.csv");

    let nightly = serde_json::json!({"Nightly": {
        "off_peak_start_hour": 22.0,
        "off_peak_end_hour": 6.0,
        "target_soc": 0.90,
    }});
    let bms_mode = serde_json::json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});
    let overrides = serde_json::json!({
        "EV": { "charging_strategy": nightly.to_string() },
        "Battery": { "bms_mode": bms_mode.to_string() },
    });
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_for(&fixture_dir())),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::days(2), Some(csv_path.clone()), 5),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Both observation actors are live; remove the earlier of the two
    // equipment so the survivor's actor shifts position in the vector.
    let names: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let ev_pos = names
        .iter()
        .position(|n| n == "EV")
        .expect("EV injected into the fixture");
    let battery_pos = names
        .iter()
        .position(|n| n == "Battery")
        .expect("Battery injected into the fixture");
    let (victim, victim_col, survivor_col) = if ev_pos < battery_pos {
        (
            "EV",
            "actor:EvDriver:EV:soc",
            "actor:BatteryManagementActor:Battery:soc",
        )
    } else {
        (
            "Battery",
            "actor:BatteryManagementActor:Battery:soc",
            "actor:EvDriver:EV:soc",
        )
    };

    // Day 1 with both actors (rows get recorded).
    for _ in 0..STEPS_PER_DAY {
        dwelling.step().expect("day-1 step");
    }
    dwelling
        .remove_equipment(victim)
        .expect("remove the victim equipment mid-run");
    // Day 2 with the shifted actor vector.
    dwelling.simulate().expect("day-2 simulate");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let victim_idx = header
        .iter()
        .position(|c| *c == victim_col)
        .unwrap_or_else(|| panic!("'{victim_col}' column missing; header: {header:?}"));
    let survivor_idx = header
        .iter()
        .position(|c| *c == survivor_col)
        .unwrap_or_else(|| panic!("'{survivor_col}' column missing; header: {header:?}"));

    let mut victim_day = [0.0_f64; 2];
    let mut survivor_day = [0.0_f64; 2];
    for (i, line) in contents.lines().skip(1).enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        let day = if i < STEPS_PER_DAY { 0 } else { 1 };
        victim_day[day] =
            victim_day[day].max(fields[victim_idx].trim().parse::<f64>().unwrap_or(0.0));
        survivor_day[day] =
            survivor_day[day].max(fields[survivor_idx].trim().parse::<f64>().unwrap_or(0.0));
    }

    assert!(
        victim_day[0] > 0.05 && survivor_day[0] > 0.05,
        "precondition: both actors' soc channels must be live before the removal, \
         got victim={:?} survivor={:?}",
        victim_day,
        survivor_day
    );
    assert_eq!(
        victim_day[1], 0.0,
        "the evicted actor's soc column must go quiet after the removal — nonzero \
         values there mean another actor's telemetry is written into it (positional \
         actor-column desync), got {}",
        victim_day[1]
    );
    assert!(
        survivor_day[1] > 0.05,
        "the surviving actor must keep reporting its own soc in its own column after \
         the removal — a quiet column means its telemetry was misattributed into the \
         evicted actor's columns, got {}",
        survivor_day[1]
    );
}

/// The checkpoint count guard: the identity-keyed restore loop iterates the
/// dwelling's equipment, so when the checkpoint holds *more* equipment states
/// than the dwelling (an equipment was removed between save and restore),
/// every surviving name still resolves in the checkpoint map and the extra
/// state would be silently dropped. The count check must fire first, naming
/// both counts.
#[test]
fn checkpoint_restore_rejects_a_shrunk_equipment_set() {
    let (config, _tmp) = fixture_dwelling_config(&fixture_dir(), true, None);

    let mut dwelling_a = hares_core::dwelling::DwellingBlueprint::from_config(config.clone())
        .expect("blueprint A")
        .build()
        .expect("build dwelling A");
    for _ in 0..2 {
        dwelling_a.step().expect("pre-save steps succeed");
    }
    let a_count = dwelling_a.equipment().len();
    let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");

    // Same config minus the injected EV spec (proven to assemble — the
    // structural tests above read its equipment): the dwelling is smaller
    // than the checkpoint.
    let mut builder_b =
        hares_core::dwelling::DwellingBlueprintBuilder::from_config(config).expect("blueprint B");
    builder_b.remove_equipment("EV").expect("the EV removes");
    let mut dwelling_b = builder_b.build().expect("build dwelling B");
    assert!(
        !dwelling_b
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "EV"),
        "precondition: the removed spec must be the one that assembled the EV"
    );
    assert_eq!(
        dwelling_b.equipment().len() + 1,
        a_count,
        "precondition: the spec removal must shrink the equipment set by exactly one"
    );

    let err = dwelling_b
        .load_checkpoint(checkpoint)
        .expect_err("a shrunk equipment set must fail the restore");
    let msg = err.to_string();
    assert!(
        msg.contains("count mismatch"),
        "the rejection must name the count mismatch — without it the restore would \
         silently drop the removed equipment's state, got: {msg}"
    );
}

/// The replacement entrance validates declared zones against the environment
/// model exactly like `add_equipment`: a replacement declaring a port for a
/// zone that does not exist would have its contributions silently dropped
/// (the thermal solver's wiring is built from env zones), so it is rejected
/// at the entrance and the original equipment stays in place.
#[test]
fn replace_equipment_rejects_unknown_zone_declaration() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let err = dwelling
        .replace_equipment(
            "Clothes Washer",
            Box::new(
                IdentityFixtureEquipment::new("FixtureSwapZone", 0)
                    .with_thermal_port(hares_types::ZoneId(99)),
            ),
        )
        .map(|_| ())
        .expect_err("a replacement declaring a non-env zone must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("does not exist in the environment model"),
        "the rejection must name the unknown-zone violation, got: {msg}"
    );
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Clothes Washer"),
        "a rejected replacement must leave the original equipment in place"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureSwapZone"),
        "the rejected replacement must not join the vector"
    );
}

/// A post-step replacement introducing a valid new thermal zone extends the
/// live table monotonically, exactly like `add_equipment`: existing
/// accumulators stay in place and the replacement's contributions accumulate
/// on subsequent steps.
#[test]
fn replace_equipment_after_stepping_extends_thermal_port_slot() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir_with_unserved_zones(), true, None);
    dwelling.step().expect("first step succeeds");
    // A real env zone the live table never allocated (no declarant at
    // assembly): valid for the environment and now appendable post-step.
    let zone = dwelling
        .latest_env()
        .zones
        .iter()
        .map(|z| z.id)
        .find(|z| !dwelling.ports.thermal.iter().any(|t| t.zone == *z))
        .expect("fixture must have an env zone with no thermal declarant");
    let existing_thermal = dwelling.ports.thermal.clone();
    dwelling
        .replace_equipment(
            "Clothes Washer",
            Box::new(IdentityFixtureEquipment::new("FixtureSwapLate", 0).with_thermal_port(zone)),
        )
        .expect("a post-step replacement with a valid new thermal zone extends the live table");
    assert_eq!(
        dwelling.ports.thermal[..existing_thermal.len()],
        existing_thermal[..],
        "existing thermal accumulators keep their order and values"
    );
    assert_eq!(
        dwelling.ports.thermal.len(),
        existing_thermal.len() + 1,
        "exactly the new zone accumulator is appended"
    );
    assert_eq!(
        dwelling.ports.thermal.last().expect("new accumulator").zone,
        zone
    );
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "FixtureSwapLate"),
        "the accepted replacement is installed"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Clothes Washer"),
        "the evicted equipment left the roster"
    );
    dwelling
        .step()
        .expect("the replacement's thermal contribution accumulates on the next step");
}

/// `clear_equipment` empties the dwelling but must never lower the
/// never-reused id counter: equipment added after a clear receives ids past
/// every id the dwelling has ever issued. A counter reset on clear would
/// reissue an id the pre-clear equipment held — and anything keyed under it
/// (a checkpoint saved before the clear, output columns) would silently
/// alias the new equipment.
#[test]
fn clear_equipment_never_reissues_prior_ids() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let assembly_max = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().id.0)
        .max()
        .expect("fixture has equipment");

    dwelling
        .clear_equipment()
        .expect("clear must refresh caches");
    assert!(
        dwelling.equipment().is_empty(),
        "clear must empty the equipment vector"
    );

    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "FixtureAfterClear",
            0,
        )))
        .expect("adding equipment after a clear must succeed");
    let new_id = id_map(&dwelling)["FixtureAfterClear"];
    assert!(
        new_id > assembly_max,
        "the id counter must survive the clear — reissuing id {new_id} \
         (≤ assembly max {assembly_max}) would alias a pre-clear equipment's identity"
    );
}

/// The `replace_equipment` entrance — the third equipment-push path, which
/// the fix plan missed — carries the same identity contract as
/// `add_equipment`: an unassigned replacement is auto-assigned a fresh
/// never-reused id, the evictee's own id is freed by the swap and may be
/// reused for the replacement, an explicit id colliding with any *other*
/// surviving equipment is rejected naming both, and a broken identity
/// write fails the swap.
#[test]
fn replace_equipment_assigns_fresh_identity_and_validates_collisions() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    let ev_id = id_map(&dwelling)["EV"];
    let (other_name, other_id) = dwelling
        .equipment()
        .iter()
        .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id.0))
        .find(|(name, _)| name != "EV")
        .expect("fixture has more than one equipment");

    // Unassigned replacement: auto-assigned a fresh id, old id leaves with
    // the evictee.
    let old = dwelling
        .replace_equipment("EV", Box::new(IdentityFixtureEquipment::new("EV", 0)))
        .expect("replace with an unassigned replacement must succeed");
    assert_eq!(old.descriptor().id.0, ev_id, "the evictee is returned");
    let new_id = id_map(&dwelling)["EV"];
    assert!(
        new_id != 0 && new_id != ev_id,
        "the replacement must receive a fresh never-reused id, got {new_id} (evictee had {ev_id})"
    );

    // The evictee's id is freed by the swap: reusing it for the replacement
    // is allowed (no collision — the old equipment left).
    dwelling
        .replace_equipment("EV", Box::new(IdentityFixtureEquipment::new("EV", new_id)))
        .expect("reusing the just-freed id must be allowed");

    // An explicit id colliding with a *different* surviving equipment is
    // rejected, naming both.
    let err = dwelling
        .replace_equipment(
            "EV",
            Box::new(IdentityFixtureEquipment::new("EV", other_id)),
        )
        .err()
        .expect("a collision with another surviving equipment must fail the swap");
    let msg = err.to_string();
    assert!(
        msg.contains("EV") && msg.contains(&other_name),
        "the collision error must name both equipment, got: {msg}"
    );

    // A broken identity write fails the swap with the postcondition
    // diagnostic pointing at the setter implementation.
    let err = dwelling
        .replace_equipment(
            "EV",
            Box::new(IdentityFixtureEquipment::new("EV", 0).with_sabotaged_setter()),
        )
        .err()
        .expect("a no-op identity write must fail the swap");
    assert!(
        err.to_string().contains("set_equipment_id"),
        "the error must point at the setter implementation, got: {err}"
    );
    // The failed swaps must not have replaced anything: the live EV still
    // carries the last successful replacement's identity.
    assert_eq!(id_map(&dwelling)["EV"], new_id);
}

/// An actor's equipment binding must follow a replacement: eviction is
/// name-based, so the actor targeting "Battery" survives a
/// `replace_equipment` that keeps the name, and the replacement receives a new
/// never-reused id. Without re-resolving the binding on the identity
/// refresh, the BMS kept reading the evictee's (now absent) id and its
/// `soc` channel pinned at the 0.0 no-observation sentinel — the exact
/// observation-misbinding class of the original bug, reintroduced through
/// the replace entrance. End to end: real assembly, battery-injected
/// fixture, BMS auto-registered, mid-run replacement, output CSV.
#[test]
fn actor_rebinds_to_replacement_equipment_after_replace() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("home.xml");
    let hpxml = tmp.path().join("fixture_battery_replace.xml");
    std::fs::write(&hpxml, inject_battery(&src)).expect("write battery-injected HPXML");

    let csv_path = tmp.path().join("battery_replace.csv");
    let bms_mode = serde_json::json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});
    let overrides = serde_json::json!({
        "Battery": { "bms_mode": bms_mode.to_string() }
    });
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_for(&fixture_dir())),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::days(2), Some(csv_path.clone()), 5),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    // Day 1 with the original battery (rows recorded; the BMS observes it).
    for _ in 0..96 {
        dwelling.step().expect("day-1 step");
    }

    // Replace the battery mid-run with a fresh, unassigned instance: the
    // replacement is auto-assigned a new never-reused id. It is configured
    // like the original for its manager (same mode and power limits), so
    // the manager stays bound to the name rather than being rebuilt.
    let Some(hares_equipment::ActorSeed::Battery {
        max_charge_w,
        max_discharge_w,
        ..
    }) = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Battery")
        .expect("the battery is installed")
        .actor_seed()
    else {
        panic!("the original battery seeds a battery manager");
    };
    let battery_cfg: hares_equipment::BatteryConfig = serde_json::from_value(serde_json::json!({
        "capacity_j": 13.5 * 3.6e6,
        "max_charge_w": max_charge_w,
        "max_discharge_w": max_discharge_w,
        "bms_mode": bms_mode.to_string(),
    }))
    .expect("minimal BatteryConfig");
    let eq_config =
        EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), battery_cfg)
            .expect("typed battery config");
    let registry = hares_equipment::EquipmentRegistry::new();
    let mut replacement = registry
        .create("Battery", eq_config.clone())
        .expect("create replacement battery");
    replacement
        .init(&eq_config, dwelling.latest_env())
        .expect("init replacement battery");
    assert_eq!(
        replacement.descriptor().id,
        hares_types::EquipmentId(0),
        "precondition: the replacement arrives unassigned"
    );
    dwelling
        .replace_equipment("Battery", replacement)
        .expect("replace the battery mid-run");

    // Day 2: the BMS must observe the *replacement* battery's SOC (default
    // initial 0.5), not the evictee's absent id.
    dwelling.simulate().expect("day-2 simulate");

    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let soc_col = header
        .iter()
        .position(|c| *c == "actor:BatteryManagementActor:Battery:soc")
        .unwrap_or_else(|| panic!("BMS soc column missing; header: {header:?}"));
    let mut post_replace_soc_max = 0.0_f64;
    let mut post_replace_soc_last = 0.0_f64;
    for line in contents.lines().skip(1 + 96) {
        // day 2 only
        if let Some(v) = line.split(',').nth(soc_col)
            && let Ok(soc) = v.trim().parse::<f64>()
        {
            post_replace_soc_max = post_replace_soc_max.max(soc);
            post_replace_soc_last = soc;
        }
    }
    assert!(
        post_replace_soc_max > 0.1,
        "the BMS must re-bind to the replacement battery and observe its SOC \
         (default initial 0.5) — a channel pinned at 0.0 after the replace means \
         the actor is still reading the evictee's id; got max soc = {post_replace_soc_max}"
    );
    // The sustained value, not a single transitional row: the first
    // post-replace step can still see the evictee's snapshot entry before
    // the end-of-step retain drops its id, so only the final row proves the
    // binding followed the replacement.
    assert!(
        post_replace_soc_last > 0.1,
        "the FINAL row's soc must reflect the replacement battery — a stale \
         binding reads the evictee's (retained-away) id and decays to the 0.0 \
         no-observation sentinel; got last soc = {post_replace_soc_last}"
    );
}

// ===========================================================================
// Identity-refresh observability: seeding and actor-binding resolution
// ===========================================================================
//
// Installing a roster change is the shared mechanism behind two contracts
// the rebind test above does not pin:
//
// - **Seeding**: equipment entering mid-run (add, replace) must be
//   observable in `equipment_core` *immediately* — before its first step
//   completes — so actors reading its output on the joining step see real
//   state instead of the no-observation sentinel. The rebind test's
//   final-row assertion cannot catch a missing seed: one blind step at the
//   join decays into identical later rows.
// - **Actor-binding resolution for user-added actors**: the resolve loop
//   runs for *every* actor on *every* refresh. Before the loop existed,
//   only the auto-seed path resolved bindings — a manually added actor
//   never resolved at all, and an actor registered before its equipment
//   existed never recovered. Both user-reachable arms are pinned here
//   through the public `add_actor` / `add_equipment` entrances and the
//   public `Dwelling::telemetry()` actor channels.

/// Equipment joining a dwelling mid-run is observable in `equipment_core`
/// on the joining step itself — the identity refresh seeds each entering
/// equipment's current core output, which is the truthful value the
/// end-of-step snapshot will write from its first step onward.
#[test]
fn midrun_added_equipment_is_observable_before_its_first_step() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    dwelling.step().expect("first step succeeds");
    let pre_add_entries = dwelling.latest_env().equipment_core.len();

    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new("FixtureJoinObs", 0)))
        .expect("mid-run add must succeed");
    let new_id = EquipmentId(id_map(&dwelling)["FixtureJoinObs"]);
    assert_eq!(
        dwelling.latest_env().equipment_core.len(),
        pre_add_entries + 1,
        "the identity refresh must seed an equipment_core entry for the \
         joining equipment — actors reading its output on the joining step \
         otherwise get the no-observation sentinel"
    );
    let fixture = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "FixtureJoinObs")
        .expect("fixture joined the vector");
    assert_eq!(
        dwelling.latest_env().equipment_core.get(&new_id),
        Some(fixture.core_output()),
        "the seeded entry must be the equipment's own current core output — \
         the value the end-of-step snapshot will commit"
    );
}

/// A manually constructed BMS for the shared resolve loop's user path. The
/// battery's default Manual mode seeds no auto-actor, so a successful
/// `add_actor` also proves no auto-registered BMS exists (the call rejects
/// duplicate actor names).
fn user_bms_actor() -> Box<dyn hares_core::actor::Actor> {
    Box::new(BatteryManagementActor::new(
        "Battery",
        BmsParams {
            bms_mode: BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 1.0,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            grid_export_rule: GridExportRule::Unrestricted,
            max_charge_w: 5.0,
            max_discharge_w: 5.0,
            price_schedule: None,
            steps_per_day: 96,
            min_dwell_steps: 0,
        },
    ))
}

/// The max observed soc of the BMS's telemetry channel over the run so
/// far — the observable for binding resolution (a resolved binding reads
/// the battery's real SOC, default initial 0.5; an unresolved one pins at
/// the 0.0 no-observation sentinel).
fn bms_observed_soc(dwelling: &Dwelling) -> f64 {
    dwelling
        .telemetry()
        .unwrap()
        .actor_telemetry
        .get("BatteryManagementActor:Battery")
        .and_then(|channels| channels.get("soc"))
        .copied()
        .unwrap_or(0.0)
}

/// A user-added actor resolves its equipment binding at registration.
/// Before the resolve loop ran for every actor, only the auto-seed path
/// resolved — a manually added BMS never resolved and its soc channel
/// stayed at the 0.0 sentinel for the whole run (the observation-misbinding
/// class through the user-actor door).
#[test]
fn user_added_actor_resolves_its_equipment_binding_on_add() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("home.xml");
    let hpxml = tmp.path().join("fixture_battery_user_actor.xml");
    std::fs::write(&hpxml, inject_battery(&src)).expect("write battery-injected HPXML");

    // The battery's control is declared `Manual`: the battery follows
    // commands, and the user BMS added below is the command source. A
    // Manual declaration seeds no auto-registered BMS, which the
    // duplicate-name check below still proves.
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_for(&fixture_dir())),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::hours(6), None, 0),
            Some(serde_json::json!({ "Battery": { "bms_mode": "\"Manual\"" } })),
            100,
            None,
        ),
        zone_manifest: None,
    };
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    dwelling.add_actor(user_bms_actor()).expect(
        "manual BMS add must succeed — a duplicate-name error would \
             mean the fixture auto-registered a BMS actor",
    );

    for _ in 0..4 {
        dwelling.step().expect("step");
    }
    let soc = bms_observed_soc(&dwelling);
    assert!(
        soc > 0.1,
        "a user-added BMS must resolve its battery binding at registration and \
         observe the battery's SOC (default initial 0.5) — a channel pinned at \
         0.0 means the binding was never resolved, got soc = {soc}"
    );
}

/// The resolve contract's recovery arm: an actor registered *before* its
/// equipment exists resolves to the documented "operate without SOC
/// feedback" mode, and the equipment joining later (here through the
/// `add_equipment` user entrance) must recover the binding on the identity
/// refresh — the actor observes the newly arrived battery from its first
/// step, rather than staying blind forever.
#[test]
fn actor_binding_recovers_when_its_equipment_arrives_later() {
    // The EV fixture carries no battery: the actor is added while its
    // equipment does not exist. Two hours of horizon: one blind step before
    // the battery joins, then the recovery steps.
    let (mut config, _tmp) = fixture_dwelling_config(&fixture_dir(), true, None);
    config.settings.sim_config.duration = Duration::hours(2);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    dwelling
        .add_actor(user_bms_actor())
        .expect("an actor added before its equipment must be accepted");

    // The documented intermediate state: with no equipment to bind, the
    // actor operates without SOC feedback — the run must proceed (the
    // actor is accepted, not an error) and its soc channel reads the 0.0
    // no-observation sentinel rather than a fabricated value.
    dwelling
        .step()
        .expect("a step with an unbound actor must succeed (the no-feedback mode)");
    let blind_soc = bms_observed_soc(&dwelling);
    assert_eq!(
        blind_soc, 0.0,
        "an unbound actor must report the no-observation sentinel, not a \
             fabricated SOC, while its equipment is absent"
    );

    // The battery joins through the user entrance — registry-built and
    // initialized, mirroring the Python adapter's add path.
    let battery_cfg: hares_equipment::BatteryConfig = serde_json::from_value(serde_json::json!({
        "capacity_j": 13.5 * 3.6e6,
        "max_charge_w": 5000.0,
        "max_discharge_w": 5000.0,
    }))
    .expect("minimal BatteryConfig");
    let eq_config =
        EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), battery_cfg)
            .expect("typed battery config");
    let registry = EquipmentRegistry::new();
    let mut battery = registry
        .create("Battery", eq_config.clone())
        .expect("create battery");
    battery
        .init(&eq_config, dwelling.latest_env())
        .expect("init battery");
    dwelling
        .add_equipment(battery)
        .expect("battery joins the dwelling");

    for _ in 0..4 {
        dwelling.step().expect("step");
    }
    let soc = bms_observed_soc(&dwelling);
    assert!(
        soc > 0.1,
        "the binding must recover when the equipment arrives — an actor \
             registered before its equipment would otherwise stay in the \
             no-SOC-feedback mode forever (the pre-fix user-actor gap), \
             got soc = {soc}"
    );
}

/// A dwelling-level safety net must fail loudly when its observation channel
/// is absent, not silently skip the check: `ev_capacity_degraded` reads four
/// static keys every real EV publishes at construction and every step, so an
/// EV-end-use equipment missing them is a wiring defect — the same
/// monitor-blindness class (I-06) the other regressions in this file pin
/// from the misattributed-reading end. Pre-fix, the gate silently skipped
/// the check whenever any key was missing, so a misbound EV passed
/// invariants unobserved.
#[test]
fn ev_capacity_check_fails_loudly_when_ev_telemetry_keys_are_absent() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    // An EV-end-use fixture whose telemetry carries none of the four static
    // keys — reachable only through a wiring defect, never through the real
    // EV constructor (which publishes them at construction, `Ev::new`).
    dwelling
        .add_equipment(Box::new(
            IdentityFixtureEquipment::new("FixtureEvAbsentTelemetry", 0)
                .with_end_use(EndUse::EV)
                .with_published_soc(0.5),
        ))
        .expect("fixture must register");
    let err = dwelling
        .step()
        .expect_err("absent static EV telemetry must fail the step loudly");
    let msg = err.to_string();
    assert!(
        msg.contains("ev_capacity_degraded") && msg.contains("FixtureEvAbsentTelemetry"),
        "the failure must name the check and the equipment, got: {msg}"
    );
}

/// The tank-node temperature invariant reads every water-heating
/// equipment's `tank_node_<i>_c` telemetry through roster-owned slot
/// caches aligned to the equipment vector. A mid-run add must rebuild
/// those caches in step with the roster, extending the scan to the new
/// entry; a cache vector left at its assembly length would truncate the
/// zip and silently stop checking the added equipment, letting a broken
/// water heater pass invariants unobserved.
#[test]
fn tank_node_invariant_reads_follow_a_mid_run_equipment_add() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), true, None);
    dwelling
        .step()
        .expect("a water-heating-free step must pass invariants");

    // A water heater whose first node is above the 100 °C tank bound is
    // caught only if the invariant scan reaches the added equipment.
    let mut heater =
        IdentityFixtureEquipment::new("MidrunTank", 0).with_end_use(EndUse::WATER_HEATING);
    heater.telemetry.insert("tank_node_0_c", 150.0);
    dwelling
        .add_equipment(Box::new(heater))
        .expect("heater must register");
    let err = dwelling
        .step()
        .expect_err("an out-of-bounds tank node must fail the step");
    assert!(
        err.to_string().contains("tank_temperature_bounds"),
        "the failure must name the tank temperature check, got: {err}"
    );
}

/// The static EV capacity gate reads its four keys through roster-owned
/// slot caches aligned to the equipment vector. Adding, removing, and
/// replacing EV equipment mid-run must rebuild those caches so the gate
/// always reads the live equipment's map: a valid EV passes, removal drops
/// it, and a replacement with absent keys fails loudly instead of reusing
/// the departed equipment's cached slots.
#[test]
fn ev_capacity_gate_follows_mid_run_roster_changes() {
    let (mut config, _fixture) = fixture_dwelling_config(&fixture_dir(), true, None);
    config.settings.sim_config.duration = Duration::hours(2);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    dwelling.step().expect("first step passes invariants");

    let derate = hares_equipment::battery::CapacityDerateModel::default().evaluate(25.0);
    let valid_ev = |name: &str| {
        let mut ev = IdentityFixtureEquipment::new(name, 0)
            .with_end_use(EndUse::EV)
            .with_published_soc(0.5);
        // usable = rated × (1 − fade) × derate(25 °C): the gate's exact
        // pass condition.
        ev.telemetry.insert(tk::CAPACITY_KWH, 60.0 * derate);
        ev.telemetry.insert(tk::CAPACITY_KWH_RATED, 60.0);
        ev.telemetry.insert(tk::CAPACITY_FADE_PCT, 0.0);
        ev.telemetry.insert(tk::BATTERY_TEMP_C, 25.0);
        ev
    };

    dwelling
        .add_equipment(Box::new(valid_ev("MidrunEv")))
        .expect("valid EV must register");
    dwelling
        .step()
        .expect("the valid EV's static keys must pass the gate");

    dwelling
        .remove_equipment("MidrunEv")
        .expect("removal must succeed");
    dwelling
        .step()
        .expect("after removal the gate passes on the remaining EV");

    dwelling
        .add_equipment(Box::new(valid_ev("MidrunEv")))
        .expect("valid EV must re-register");
    dwelling
        .step()
        .expect("the re-added EV's static keys must populate its read caches");
    // Replacing it with one whose static keys are absent must re-run the
    // gate on the replacement's map, not the departed equipment's slots.
    let replacement = IdentityFixtureEquipment::new("MidrunEv", 0)
        .with_end_use(EndUse::EV)
        .with_published_soc(0.5);
    dwelling
        .replace_equipment("MidrunEv", Box::new(replacement))
        .expect("replace must succeed");
    let err = dwelling
        .step()
        .expect_err("the replacement's absent static keys must fail the step");
    assert!(
        err.to_string().contains("ev_capacity_degraded"),
        "the failure must name the capacity check, got: {err}"
    );
}

/// The same monitor-blindness class, one gate up in the same invariant
/// loop: an EV-end-use equipment whose internal SOC is outside `[0, 1]`
/// reaches the dwelling as an absent core-output SOC (the `Soc`
/// conversion nulls the out-of-range value instead of surfacing it), and
/// the always-on `soc_bounds` check fails the step on the absent SOC
/// instead of skipping it silently. The four static capacity keys are
/// present and consistent so that the adjacent `ev_capacity_degraded`
/// gate passes, isolating the `soc_bounds` behavior under test.
///
/// The gate asserts the full loud-error contract: the failure names the
/// check (`soc_bounds`) and the offending equipment, mirroring the
/// sibling `ev_capacity_degraded` gate's message assertion, so a
/// regression to a generic error message goes red here too.
#[test]
fn ev_soc_check_fails_loudly_when_core_output_soc_is_absent() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let mut ev = IdentityFixtureEquipment::new("EvAbsentSoc", 0).with_end_use(EndUse::EV);
    // Consistent values — usable = rated × (1 − fade) × derate(25 °C), the
    // exact pass condition of `check_ev_capacity_degraded` — so the
    // adjacent gate stays green and the only behavior under test is the
    // `soc_bounds` loud failure on the absent SOC.
    let derate = hares_equipment::battery::CapacityDerateModel::default().evaluate(25.0);
    ev.telemetry.insert(tk::CAPACITY_KWH, 60.0 * derate);
    ev.telemetry.insert(tk::CAPACITY_KWH_RATED, 60.0);
    ev.telemetry.insert(tk::CAPACITY_FADE_PCT, 0.0);
    ev.telemetry.insert(tk::BATTERY_TEMP_C, 25.0);
    dwelling
        .add_equipment(Box::new(ev))
        .expect("EV must register");
    let err = dwelling
        .step()
        .expect_err("absent core-output SOC must fail the step loudly");
    let msg = err.to_string();
    assert!(
        msg.contains("soc_bounds") && msg.contains("EvAbsentSoc"),
        "the failure must name the check and the equipment, got: {msg}"
    );
}

/// Live spec-backed additions and replacements follow the same never-reused
/// identity contract as the trait-object entrances: auto-assignment starts
/// past the live roster's ids, a replacement takes a fresh id, an explicit
/// unique id is honoured and advances the counter, and a colliding, zero, or
/// unassigned id is rejected without consuming the counter.
#[test]
fn live_spec_mutations_follow_the_never_reused_identity_contract() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let max_id_before = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().id.0)
        .max()
        .expect("fixture has equipment");

    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Baseboard", "Spec A"))
        .expect("first live spec add succeeds");
    let id_a = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Spec A")
        .expect("Spec A is live")
        .descriptor()
        .id;
    assert!(
        id_a.0 > max_id_before,
        "auto-assigned spec id {} must exceed the live roster's max {max_id_before}",
        id_a.0
    );

    let old = dwelling
        .replace_equipment_spec(
            "Spec A",
            common::live_matrix_spec("Electric Baseboard", "Spec B"),
        )
        .expect("spec replacement succeeds");
    assert_eq!(old.descriptor().id, id_a);
    let id_b = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Spec B")
        .expect("Spec B is live")
        .descriptor()
        .id;
    assert_ne!(
        id_b, id_a,
        "a fresh replacement never reuses the evicted equipment's id"
    );
    assert!(id_b.0 > id_a.0, "the replacement id advances monotonically");

    // An explicit unique id survives and advances the next auto-assignment.
    let mut explicit = common::live_matrix_spec("Electric Baseboard", "Spec Explicit");
    explicit
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(5000));
    dwelling
        .add_equipment_spec(explicit)
        .expect("explicit unique id is accepted");
    let explicit_id = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Spec Explicit")
        .expect("Spec Explicit is live")
        .descriptor()
        .id;
    assert_eq!(explicit_id, EquipmentId(5000));

    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Baseboard", "Spec C"))
        .expect("the next auto-assigned spec succeeds");
    let id_c = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Spec C")
        .expect("Spec C is live")
        .descriptor()
        .id;
    assert!(
        id_c.0 > 5000,
        "the counter advanced past the explicit id, got {}",
        id_c.0
    );

    // A colliding explicit id is rejected with the duplicate-id diagnosis and
    // leaves the counter untouched.
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let mut colliding = common::live_matrix_spec("Electric Baseboard", "Spec Collision");
    colliding
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(id_c.0));
    let err = dwelling
        .add_equipment_spec(colliding)
        .expect_err("colliding explicit id must reject");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. })
            && err.to_string().contains("duplicate equipment id"),
        "the collision names the duplicate id: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before
    );
    dwelling
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Baseboard",
            "Spec After Collision",
        ))
        .expect("the rejected collision consumed no id");
    let id_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Spec After Collision")
        .expect("Spec After Collision is live")
        .descriptor()
        .id;
    assert!(
        id_after.0 > id_c.0,
        "the next id after a rejected collision advances from the last accepted id"
    );

    // Explicit zero is rejected through the four-way unassigned-id diagnosis.
    let mut zero_id = common::live_matrix_spec("Electric Baseboard", "Spec Zero");
    zero_id
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(0));
    let err = dwelling
        .add_equipment_spec(zero_id)
        .expect_err("explicit zero must reject");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. })
            && err.to_string().contains("sentinel")
            && err.to_string().contains("remove the field"),
        "explicit zero is diagnosed as the unassigned sentinel: {err}"
    );
}

#[test]
fn live_spec_add_rejects_an_id_retired_by_an_earlier_removal() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let target = dwelling.equipment()[0].descriptor().name.clone();
    let retired_id = dwelling.equipment()[0].descriptor().id;
    let _removed = dwelling
        .remove_equipment(&target)
        .expect("the original equipment leaves the roster");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let mut replacement = common::live_matrix_spec("Electric Baseboard", "Historical Id Reuse");
    replacement
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(retired_id.0));

    let err = dwelling
        .add_equipment_spec(replacement)
        .expect_err("an id retired by an earlier removal must never be issued again");
    assert!(
        err.to_string().contains("equipment id"),
        "the historical identity rejection names the equipment id: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected historical id reuse leaves the dwelling unchanged"
    );
}

/// An explicit `u32::MAX` cannot advance the spec identity high-water mark.
/// It must be refused rather than accepted, removed, and automatically issued
/// again to a later spec-backed unit.
#[test]
fn live_spec_add_rejects_explicit_max_without_advancing_identity_history() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let mut boundary = common::live_matrix_spec("Electric Baseboard", "Boundary Id");
    boundary
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(u32::MAX));

    let err = dwelling
        .add_equipment_spec(boundary)
        .expect_err("an id past the representable high-water mark must fail closed");
    assert!(
        err.to_string().contains("u32::MAX"),
        "the boundary rejection names the unadvanceable id: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected boundary id leaves the dwelling unchanged"
    );
}

/// Once an explicit `MAX - 1` advances the counter to `MAX`, automatic
/// assignment is exhausted and must fail before issuing a removable id.
#[test]
fn live_spec_auto_assignment_fails_closed_at_exhausted_identity_counter() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let mut predecessor = common::live_matrix_spec("Electric Baseboard", "Last Usable Id");
    predecessor
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(u32::MAX - 1));
    dwelling
        .add_equipment_spec(predecessor)
        .expect("the last id with a representable successor joins");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");

    let err = dwelling
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Baseboard",
            "Exhausted Id",
        ))
        .expect_err("automatic assignment must stop at the exhausted counter");
    assert!(
        err.to_string().contains("u32::MAX"),
        "the exhaustion rejection names the boundary: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the exhausted automatic assignment leaves the dwelling unchanged"
    );
}

#[test]
fn trait_object_add_rejects_explicit_max_without_advancing_identity_history() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");

    let err = dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "Trait Boundary Id",
            u32::MAX,
        )))
        .expect_err("the trait-object boundary id must fail closed");
    assert!(
        err.to_string().contains("u32::MAX"),
        "the boundary rejection names the unadvanceable id: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected trait-object boundary id leaves the dwelling unchanged"
    );
}

#[test]
fn trait_object_auto_assignment_fails_closed_at_exhausted_identity_counter() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "Trait Last Usable Id",
            u32::MAX - 1,
        )))
        .expect("the last id with a representable successor joins");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");

    let err = dwelling
        .add_equipment(Box::new(IdentityFixtureEquipment::new(
            "Trait Exhausted Id",
            0,
        )))
        .expect_err("automatic trait-object assignment must stop at the exhausted counter");
    assert!(
        err.to_string().contains("u32::MAX"),
        "the exhaustion rejection names the boundary: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the exhausted trait-object assignment leaves the dwelling unchanged"
    );
}

#[test]
fn live_spec_replacement_rejects_reusing_the_evicted_equipment_id() {
    let mut dwelling = build_fixture_dwelling(&fixture_dir(), false, None);
    let target = dwelling.equipment()[0].descriptor().name.clone();
    let evicted_id = dwelling.equipment()[0].descriptor().id;
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let mut replacement = common::live_matrix_spec("Electric Baseboard", &target);
    replacement
        .parameters
        .insert("equipment_id".to_string(), serde_json::json!(evicted_id.0));

    let err = match dwelling.replace_equipment_spec(&target, replacement) {
        Ok(_) => panic!("a replacement must never reuse the evicted equipment's identity"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("duplicate equipment id"),
        "the reused identity is rejected as a live collision: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected replacement leaves the original equipment and identity intact"
    );
}
