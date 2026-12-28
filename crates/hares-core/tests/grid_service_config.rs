//! The declarative grid service config's runtime contract: the
//! `[simulation.grid]` service reaches the environment baseline, composes
//! with the runtime voltage and frequency overrides, and survives a
//! checkpoint restore.
//!
//! The declared service is the single source of truth for the nominal
//! frequency and baseline voltage. A runtime override replaces the
//! instantaneous frequency and voltage only; the nominal frequency is never
//! overwritten, and neither override clobbers the other.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use hares_core::{Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_types::{BusbarRule, ElectricalService, ElectricalStandard, GridState, ServicePhase};
use rand::Rng;

/// A minimal synthetic-TOML dwelling whose declared grid service is the
/// given frequency and baseline voltage. The synthetic path is the
/// `SyntheticTomlConfig` surface the `[simulation.grid]` table parses into.
fn write_grid_toml(path: &Path, frequency_hz: f64, voltage_pu: f64) {
    write_grid_toml_with_service(path, frequency_hz, voltage_pu, None);
}

/// As [`write_grid_toml`], with an optional declared electrical service
/// (a preset name or an inline table).
fn write_grid_toml_with_service(
    path: &Path,
    frequency_hz: f64,
    voltage_pu: f64,
    service: Option<&str>,
) {
    let service_line = service
        .map(|service| format!("service = {service}\n"))
        .unwrap_or_default();
    let content = format!(
        r#"building_id = 9403

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0

[simulation.grid]
frequency_hz = {frequency_hz}
voltage_pu = {voltage_pu}
{service_line}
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
"#
    );
    fs::write(path, content).expect("write synthetic TOML");
}

fn build_dwelling(tag: &str, frequency_hz: f64, voltage_pu: f64) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_grid_toml(&toml_path, frequency_hz, voltage_pu);
    Dwelling::from_toml_config(&toml_path).expect("build dwelling")
}

fn build_zero_export_dwelling(tag: &str) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_grid_toml(&toml_path, 60.0, 1.0);
    let content = fs::read_to_string(&toml_path)
        .expect("read synthetic TOML")
        .replace(
            "voltage_pu = 1\n",
            "voltage_pu = 1\nsite_export_limit_w = 0.0\n",
        );
    fs::write(&toml_path, content).expect("write zero-export TOML");
    Dwelling::from_toml_config(&toml_path).expect("build zero-export dwelling")
}

fn add_constant_load(dwelling: &mut Dwelling, power_w: f64) {
    use hares_equipment::scheduled_load::ScheduledLoad;
    use hares_equipment::{Equipment, EquipmentConfig};
    use hares_types::EndUse;
    use std::collections::HashMap;

    let env = dwelling.latest_env().clone();
    let mut raw = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), power_w.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut load = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Lighting");
    load.init(&config, &env).expect("init scheduled load");
    dwelling.add_equipment(Box::new(load)).expect("add load");
}

fn fifty_hz_service() -> GridState {
    GridState {
        voltage_pu: 0.96,
        frequency_hz: 50.0,
        nominal_frequency_hz: 50.0,
        island_bus_voltage_pu: None,
        main_energized_fraction: 1.0,
        sub_buses: Vec::new(),
    }
}

/// The declared service is published on `latest_env().grid` from
/// construction onward: a 50 Hz / 0.96 pu dwelling exposes it before the
/// first step and every step after.
#[test]
fn declared_grid_service_is_published_before_and_after_stepping() {
    let mut dwelling = build_dwelling("grid-baseline", 50.0, 0.96);
    assert_eq!(
        dwelling.latest_env().grid,
        fifty_hz_service(),
        "the declared service is the initial environment grid"
    );
    dwelling.step().expect("a step with the declared service");
    assert_eq!(
        dwelling.latest_env().grid,
        fifty_hz_service(),
        "the declared service survives the step"
    );
}

/// A declared electrical service survives the build: the dwelling's launch
/// config still resolves the configured preset for launch-config readers,
/// while the dwelling and its equipment own the corresponding live service.
#[test]
fn declared_electrical_service_resolves_from_the_built_dwelling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("grid-service.toml");
    write_grid_toml_with_service(&toml_path, 50.0, 0.96, Some("\"iec_three_phase_400v\""));
    let dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
    assert_eq!(
        dwelling.sim_config().grid.resolved_service(),
        hares_input::ElectricalService::iec_three_phase_400v()
    );
}

/// An undeclared service resolves to the split-phase default on the built
/// dwelling's launch config, preserving the existing config-level contract.
#[test]
fn undeclared_electrical_service_resolves_to_split_phase() {
    let dwelling = build_dwelling("grid-default-service", 60.0, 1.0);
    assert_eq!(
        dwelling.sim_config().grid.resolved_service(),
        hares_input::ElectricalService::north_america_split_phase()
    );
}

/// `set_grid_voltage` composes onto the declared service: the instantaneous
/// frequency and the nominal frequency stay the declared 50 Hz.
#[test]
fn set_grid_voltage_preserves_the_declared_frequency() {
    let mut dwelling = build_dwelling("grid-voltage", 50.0, 0.96);
    dwelling
        .set_grid_voltage(0.85)
        .expect("an in-band voltage override");
    dwelling.step().expect("the step applies the override");
    let grid = dwelling.latest_env().grid.clone();
    assert_eq!(grid.voltage_pu, 0.85);
    assert_eq!(grid.frequency_hz, 50.0, "the declared frequency survives");
    assert_eq!(
        grid.nominal_frequency_hz, 50.0,
        "the declared nominal frequency survives"
    );
}

/// `set_frequency` composes onto the declared service: the baseline voltage
/// stays the declared 0.96 pu and the nominal frequency stays 50 Hz.
#[test]
fn set_frequency_preserves_the_declared_voltage() {
    let mut dwelling = build_dwelling("grid-frequency", 50.0, 0.96);
    dwelling
        .set_frequency(49.2)
        .expect("an in-band frequency override");
    dwelling.step().expect("the step applies the override");
    let grid = dwelling.latest_env().grid.clone();
    assert_eq!(grid.voltage_pu, 0.96, "the declared voltage survives");
    assert_eq!(grid.frequency_hz, 49.2);
    assert_eq!(
        grid.nominal_frequency_hz, 50.0,
        "the declared nominal frequency survives the disturbance"
    );
}

/// Both override channels compose on the declared service regardless of
/// which channel the caller sets first.
#[test]
fn voltage_and_frequency_overrides_compose_in_either_order() {
    let expected = GridState {
        voltage_pu: 0.85,
        frequency_hz: 49.2,
        nominal_frequency_hz: 50.0,
        island_bus_voltage_pu: None,
        main_energized_fraction: 1.0,
        sub_buses: Vec::new(),
    };

    let mut frequency_first = build_dwelling("grid-frequency-first", 50.0, 0.96);
    frequency_first
        .set_frequency(49.2)
        .expect("an in-band frequency override");
    frequency_first
        .set_grid_voltage(0.85)
        .expect("an in-band voltage override");
    frequency_first
        .step()
        .expect("the step applies both overrides");
    assert_eq!(frequency_first.latest_env().grid, expected);

    let mut voltage_first = build_dwelling("grid-voltage-first", 50.0, 0.96);
    voltage_first
        .set_grid_voltage(0.85)
        .expect("an in-band voltage override");
    voltage_first
        .set_frequency(49.2)
        .expect("an in-band frequency override");
    voltage_first
        .step()
        .expect("the step applies both overrides");
    assert_eq!(voltage_first.latest_env().grid, expected);
}

/// The deviation warning is measured against the declared nominal, not a
/// fixed 60 Hz: a 50 Hz service's 5.0 Hz threshold is crossed at 5.1 Hz of
/// deviation and not at 4.9 Hz.
#[test]
fn set_frequency_warns_only_beyond_five_hz_from_the_declared_nominal() {
    let mut dwelling = build_dwelling("grid-warning", 50.0, 0.96);
    let subscriber = Arc::new(WarningRecorder {
        events: Mutex::new(Vec::new()),
    });
    let guard = tracing::subscriber::set_default(subscriber.clone());
    dwelling
        .set_frequency(54.9)
        .expect("a 4.9 Hz deviation is accepted");
    assert_eq!(subscriber.count(), 0, "4.9 Hz does not warn");
    dwelling
        .set_frequency(55.0)
        .expect("exactly a 5.0 Hz deviation is accepted");
    dwelling
        .set_frequency(45.0)
        .expect("exactly a -5.0 Hz deviation is accepted");
    assert_eq!(
        subscriber.count(),
        0,
        "the threshold is strict: exactly 5.0 Hz does not warn"
    );
    dwelling
        .set_frequency(44.9)
        .expect("a 5.1 Hz deviation is accepted");
    assert_eq!(subscriber.count(), 1, "5.1 Hz warns once");
    let events = subscriber.events();
    let event = &events[0];
    assert_eq!(event.requested_frequency_hz, Some(44.9));
    assert_eq!(event.nominal_frequency_hz, Some(50.0));
    drop(events);
    drop(guard);
}

/// A checkpoint saved on a 50 Hz dwelling restores the declared service:
/// the nominal frequency and baseline voltage are the restored
/// environment's grid, and they persist across post-restore steps.
#[test]
fn checkpoint_restore_preserves_the_declared_grid_service() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("grid-checkpoint.toml");
    write_grid_toml(&toml_path, 50.0, 0.96);

    let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    let checkpoint = dwelling_a.save_checkpoint().expect("save the checkpoint");

    let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
    dwelling_b
        .load_checkpoint(checkpoint)
        .expect("restore the checkpoint");
    assert_eq!(
        dwelling_b.latest_env().grid,
        fifty_hz_service(),
        "the restored environment carries the declared service"
    );

    for _ in 0..3 {
        dwelling_b.step().expect("post-restore step");
    }
    assert_eq!(
        dwelling_b.latest_env().grid,
        fifty_hz_service(),
        "the declared service survives the post-restore steps"
    );
}

/// Restoring over a dwelling whose driver already re-applied a disturbance
/// recomputes the last step's environment through that override without
/// allowing its instantaneous frequency to replace the declared nominal.
#[test]
fn checkpoint_restore_preserves_nominal_with_an_active_disturbance() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("grid-checkpoint-disturbance.toml");
    write_grid_toml(&toml_path, 50.0, 0.96);

    let mut original = Dwelling::from_toml_config(&toml_path).expect("build original");
    original.step().expect("step before the checkpoint");
    let checkpoint = original.save_checkpoint().expect("save checkpoint");

    let mut restored = Dwelling::from_toml_config(&toml_path).expect("build restored");
    restored
        .set_grid_voltage(0.85)
        .expect("re-apply the voltage disturbance");
    restored
        .set_frequency(49.2)
        .expect("re-apply the frequency disturbance");
    restored
        .load_checkpoint(checkpoint)
        .expect("restore over the active disturbance");

    let expected = GridState {
        voltage_pu: 0.85,
        frequency_hz: 49.2,
        nominal_frequency_hz: 50.0,
        island_bus_voltage_pu: None,
        main_energized_fraction: 1.0,
        sub_buses: Vec::new(),
    };
    assert_eq!(restored.latest_env().grid, expected);
    restored.step().expect("step after the restore");
    assert_eq!(restored.latest_env().grid, expected);
}

struct WarningEvent {
    requested_frequency_hz: Option<f64>,
    nominal_frequency_hz: Option<f64>,
}

/// Records WARN events without coupling the assertion to their prose.
struct WarningRecorder {
    events: Mutex<Vec<WarningEvent>>,
}

#[derive(Default)]
struct EventVisitor {
    requested_frequency_hz: Option<f64>,
    nominal_frequency_hz: Option<f64>,
}

impl tracing::field::Visit for EventVisitor {
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        match field.name() {
            "requested_frequency_hz" => self.requested_frequency_hz = Some(value),
            "nominal_frequency_hz" => self.nominal_frequency_hz = Some(value),
            _ => {}
        }
    }
}

impl tracing::Subscriber for WarningRecorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        self.events().push(WarningEvent {
            requested_frequency_hz: visitor.requested_frequency_hz,
            nominal_frequency_hz: visitor.nominal_frequency_hz,
        });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

impl WarningRecorder {
    fn events(&self) -> std::sync::MutexGuard<'_, Vec<WarningEvent>> {
        self.events.lock().expect("warning events lock")
    }

    fn count(&self) -> usize {
        self.events().len()
    }
}

// ---------------------------------------------------------------------------
// Site export limit
// ---------------------------------------------------------------------------

fn repo_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A `SelfConsumption` battery override so the sample's pack dispatches.
fn self_consumption_overrides() -> serde_json::Value {
    serde_json::json!({
        "Battery": {
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 1.0,
                    "solar_only_charging": false,
                    "surplus_deadband_w": 0.0
                }
            }
        }
    })
}

/// A simulated grid service starting at a June midday with the given site
/// export limit and baseline voltage. The 48 h horizon covers the overnight
/// storage discharge as well as the solar day.
fn site_limit_sim_config(limit_w: Option<f64>, voltage_pu: f64) -> hares_input::SimulationConfig {
    let mut sim = hares_input::SimulationConfig::from_toml(
        r#"
start_time = "2023-06-01T10:00:00-07:00"
duration = 172800
time_res = 900
"#,
    )
    .expect("the sim config parses");
    sim.grid.voltage_pu = voltage_pu;
    sim.grid.site_export_limit_w = limit_w;
    sim
}

/// The sample PV-plus-battery dwelling on a declared site export limit. The
/// standalone PV and AC battery exercise the coordinated pipeline's source
/// and storage phases.
fn pv_battery_dwelling(limit_w: Option<f64>, voltage_pu: f64) -> Dwelling {
    pv_battery_dwelling_with_overrides(limit_w, voltage_pu, self_consumption_overrides())
}

fn pv_battery_dwelling_with_overrides(
    limit_w: Option<f64>,
    voltage_pu: f64,
    overrides: serde_json::Value,
) -> Dwelling {
    pv_battery_dwelling_with_overrides_and_warmup(
        limit_w,
        voltage_pu,
        overrides,
        hares_input::Warmup::default(),
    )
}

fn pv_battery_dwelling_with_overrides_and_warmup(
    limit_w: Option<f64>,
    voltage_pu: f64,
    overrides: serde_json::Value,
    warmup: hares_input::Warmup,
) -> Dwelling {
    let root = repo_root();
    let mut sim = site_limit_sim_config(limit_w, voltage_pu);
    sim.warmup = warmup;
    Dwelling::from_config(hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        ),
        schedule: Some(hares_input::InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: hares_input::DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: hares_core::DwellingSettings::new(sim, Some(overrides), 1, None),
        zone_manifest: None,
    })
    .expect("the pv-battery dwelling builds")
}

/// The sample AC battery dwelling with a `dc_pv` override that turns it into
/// a DC-coupled hybrid behind its own inverter, on a declared site export
/// limit.
fn hybrid_dwelling(limit_w: Option<f64>, capacity_w: f64) -> Dwelling {
    hybrid_dwelling_with_overrides(limit_w, capacity_w, 900, self_consumption_overrides())
}

fn hybrid_dwelling_with_overrides(
    limit_w: Option<f64>,
    capacity_w: f64,
    time_res_s: i64,
    overrides: serde_json::Value,
) -> Dwelling {
    hybrid_dwelling_with_overrides_at(
        limit_w,
        capacity_w,
        time_res_s,
        overrides,
        "2023-06-01T10:00:00-07:00",
    )
}

fn hybrid_dwelling_with_overrides_at(
    limit_w: Option<f64>,
    capacity_w: f64,
    time_res_s: i64,
    mut overrides: serde_json::Value,
    start_time: &str,
) -> Dwelling {
    let root = repo_root();
    overrides["Battery"]["dc_pv"] = serde_json::json!({
        "capacity_w": capacity_w,
        "tilt_deg": 20.0,
        "azimuth_deg": 180.0
    });
    overrides["Battery"]["inverter_ac_limit_w"] = serde_json::json!(5000.0);
    let mut sim = site_limit_sim_config(limit_w, 1.0);
    sim.start_time = chrono::DateTime::parse_from_rfc3339(start_time).expect("start time parses");
    sim.time_res = chrono::Duration::seconds(time_res_s);
    Dwelling::from_config(hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-battery.xml"),
        ),
        schedule: Some(hares_input::InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: hares_input::DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: hares_core::DwellingSettings::new(sim, Some(overrides), 1, None),
        zone_manifest: None,
    })
    .expect("the hybrid dwelling builds")
}

/// The declared site export limit parses from `[simulation.grid]` and
/// defaults to `None`.
#[test]
fn site_export_limit_parses_and_defaults_to_none() {
    let defaulted = hares_input::SimulationConfig::from_toml(
        "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
    )
    .expect("base config");
    assert_eq!(defaulted.grid.site_export_limit_w, None);

    let declared = hares_input::SimulationConfig::from_toml(
        "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600\n[grid]\nsite_export_limit_w = 0.0",
    )
    .expect("config with a site export limit");
    assert_eq!(
        declared.grid.site_export_limit_w,
        Some(0.0),
        "0.0 is the strict zero-export contract"
    );
    let json = serde_json::to_vec(&declared).expect("serialize config to JSON");
    let from_json: hares_input::SimulationConfig =
        serde_json::from_slice(&json).expect("parse config from JSON");
    from_json.validate().expect("JSON config validates");
    assert_eq!(from_json.grid.site_export_limit_w, Some(0.0));
}

/// Negative, NaN and infinite site export limits fail closed with the field
/// named.
#[test]
fn site_export_limit_rejects_negative_and_non_finite() {
    for spelling in ["-1.0", "nan", "inf", "-inf"] {
        let toml = format!(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600\n[grid]\nsite_export_limit_w = {spelling}"
        );
        let err = hares_input::SimulationConfig::from_toml(&toml)
            .expect_err("the TOML boundary rejects a bad site export limit");
        assert!(
            err.to_string().contains("site_export_limit_w"),
            "the error names the field: {err}"
        );
    }
    for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut config = hares_input::SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("base config");
        config.grid.site_export_limit_w = Some(bad);
        let err = config
            .validate()
            .expect_err("a bad site export limit must fail closed");
        assert!(
            err.to_string().contains("site_export_limit_w"),
            "the error names the field: {err}"
        );
    }
}

/// Strict zero-export holds every step across the standalone PV and the AC
/// battery.
#[test]
fn strict_zero_export_holds_across_pv_and_battery() {
    let mut dwelling = pv_battery_dwelling(Some(0.0), 1.0);
    for step in 0..24 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("step {step}: {err:?}"));
        assert!(
            result.net_electric_power_w >= -1e-6,
            "step {step}: net {} W exports under strict zero-export",
            result.net_electric_power_w
        );
    }
}

/// Moving storage ahead of standalone PV must not strand solar charging:
/// the AC battery absorbs the same-step surplus without importing at the
/// default and required non-unity ZIP scales.
#[test]
fn zero_export_ac_battery_charges_from_standalone_pv_surplus() {
    for zip_scale in [0.9, 1.0, 1.05] {
        let mut overrides = self_consumption_overrides();
        overrides["Battery"]["bms_mode"]["SelfConsumption"]["solar_only_charging"] =
            serde_json::json!(true);
        overrides["Battery"]["initial_soc"] = serde_json::json!(0.2);
        overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
        overrides["PV"] = serde_json::json!({"capacity_w": 12_000.0});
        let mut dwelling = pv_battery_dwelling_with_overrides_and_warmup(
            Some(0.0),
            zip_scale,
            overrides,
            hares_input::Warmup::Disabled,
        );
        install_zip_solver(&mut dwelling, 0.0, 1.0, 0.0);

        let mut solar_charge_seen = false;
        for step in 0..24 {
            let result = dwelling
                .step()
                .unwrap_or_else(|err| panic!("zip {zip_scale} step {step}: {err:?}"));
            assert!(
                result.net_electric_power_w >= -1e-6,
                "zip {zip_scale} step {step}: net {} W exports under strict zero-export",
                result.net_electric_power_w
            );
            let mut pv_w = 0.0;
            let mut battery_w = 0.0;
            for equipment in dwelling.equipment() {
                match equipment.descriptor().name.as_str() {
                    "Battery" => {
                        battery_w = equipment
                            .telemetry()
                            .get("active_power_kw")
                            .expect("battery power telemetry");
                    }
                    name if name.starts_with("PV") => {
                        pv_w += equipment
                            .telemetry()
                            .get("ac_power_kw")
                            .expect("PV power telemetry");
                    }
                    _ => {}
                }
            }
            if battery_w > 100.0 {
                assert!(pv_w > 0.0, "solar-only charging requires same-step PV");
                assert!(
                    result.net_electric_power_w <= 1e-6,
                    "zip {zip_scale} step {step}: solar-only charging imported {} W",
                    result.net_electric_power_w
                );
                solar_charge_seen = true;
            }
        }
        assert!(
            solar_charge_seen,
            "zip {zip_scale}: the AC battery must charge from a standalone-PV surplus"
        );
    }
}

/// A hybrid also sees standalone PV before the source phase: its AC input can
/// absorb that surplus alongside its integrated DC array without grid flow.
#[test]
fn standalone_pv_charges_hybrid_ac_input_without_grid_flow() {
    let mut overrides = self_consumption_overrides();
    overrides["Battery"]["bms_mode"]["SelfConsumption"]["solar_only_charging"] =
        serde_json::json!(true);
    overrides["Battery"]["initial_soc"] = serde_json::json!(0.2);
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    overrides["Battery"]["dc_pv"] = serde_json::json!({
        "capacity_w": 4000.0,
        "tilt_deg": 20.0,
        "azimuth_deg": 180.0
    });
    overrides["Battery"]["inverter_ac_limit_w"] = serde_json::json!(5000.0);
    overrides["PV"] = serde_json::json!({"capacity_w": 4000.0});
    let mut dwelling = pv_battery_dwelling_with_overrides_and_warmup(
        Some(0.0),
        1.0,
        overrides,
        hares_input::Warmup::Disabled,
    );

    let mut ac_charge_seen = false;
    for step in 0..2 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("step {step}: {err:?}"));
        assert!(
            result.net_electric_power_w >= -1e-6,
            "step {step}: net {} W exports under strict zero-export",
            result.net_electric_power_w
        );
        let battery_w = dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == "Battery")
            .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
            .expect("hybrid AC power telemetry");
        if battery_w > 100.0 {
            assert!(
                result.net_electric_power_w <= 1e-6,
                "step {step}: standalone-PV charging imported {} W",
                result.net_electric_power_w
            );
            ac_charge_seen = true;
        }
    }
    assert!(
        ac_charge_seen,
        "the hybrid must absorb standalone PV through its AC input"
    );
}

/// Successive storage devices see earlier charging against the same prepared
/// PV surplus, rather than each charging as though the whole surplus were new.
#[test]
fn prepared_pv_surplus_is_shared_across_ac_batteries() {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};

    let mut overrides = self_consumption_overrides();
    overrides["Battery"]["bms_mode"]["SelfConsumption"]["solar_only_charging"] =
        serde_json::json!(true);
    overrides["Battery"]["initial_soc"] = serde_json::json!(0.2);
    overrides["Battery"]["max_charge_w"] = serde_json::json!(1000.0);
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    overrides["PV"] = serde_json::json!({"capacity_w": 4000.0});
    let mut dwelling = pv_battery_dwelling_with_overrides_and_warmup(
        Some(0.0),
        1.0,
        overrides,
        hares_input::Warmup::Disabled,
    );
    let config = EquipmentConfig::from_typed(
        "Battery2".to_string(),
        "Battery".to_string(),
        serde_json::from_value::<BatteryConfig>(serde_json::json!({
            "capacity_j": 36_000_000.0,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "initial_soc": 0.2,
            "initial_cell_temp_c": 20.0,
            "standby_power_w": 0.0,
            "bms_mode": "Manual"
        }))
        .expect("second battery config"),
    )
    .expect("typed second battery config");
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init second battery");
    dwelling
        .add_equipment(Box::new(battery))
        .expect("add second battery");

    let result = dwelling.step().expect("shared solar charging step");
    assert!(
        result.net_electric_power_w.abs() < 1e-6,
        "charging must consume the prepared surplus without grid flow: {} W",
        result.net_electric_power_w
    );
    let charge_w: Vec<f64> = ["Battery", "Battery2"]
        .into_iter()
        .map(|name| {
            dwelling
                .equipment()
                .iter()
                .find(|equipment| equipment.descriptor().name == name)
                .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
                .expect("battery charge telemetry")
        })
        .collect();
    assert!(
        charge_w[0] > 100.0 && charge_w[1] > 100.0,
        "both packs must charge from the shared surplus: {charge_w:?}"
    );
    assert!(
        charge_w[0] <= 1000.0 + 1e-6,
        "the first pack respects its own charge ceiling: {} W",
        charge_w[0]
    );
}

/// The same dwelling without a limit exports, so the zero-export assertion
/// above is not vacuous.
#[test]
fn uncapped_pv_battery_dwelling_exports() {
    let mut dwelling = pv_battery_dwelling(None, 1.0);
    let mut min_net_w = f64::INFINITY;
    for step in 0..24 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("step {step}: {err:?}"));
        min_net_w = min_net_w.min(result.net_electric_power_w);
    }
    assert!(
        min_net_w < -100.0,
        "the uncapped sample must export for the cap to matter: {min_net_w} W"
    );
}

/// Install a crate-owned electrical solver with explicit ZIP coefficients on
/// a dwelling. The production assembly always builds constant-power
/// coefficients (`z == 1.0`); this drives the coordinated budget's
/// `load * z` term at a non-unity scale.
fn install_zip_solver(dwelling: &mut Dwelling, z: f64, i: f64, p: f64) {
    use hares_envelope::{ElectricalSolver, ElectricalSolverConfig, SolverZipCoefficients};
    dwelling.electrical_solver = ElectricalSolver::new(ElectricalSolverConfig {
        zip: SolverZipCoefficients::new(z, i, p).expect("valid ZIP coefficients"),
        nominal_voltage_pu: 1.0,
    })
    .expect("electrical solver");
}

/// The site limit holds across non-unity ZIP load scales. A pure-current ZIP
/// solver makes the effective load scale equal the declared bus voltage, so
/// the `z = 0.9` and `z = 1.05` cases are exercised exactly rather than as a
/// unity no-op. The two-day horizon covers the overnight battery discharge,
/// where the storage's local service is the binding term.
#[test]
fn site_export_limit_holds_across_non_unity_zip_scales() {
    for zip_scale in [0.9, 1.0, 1.05] {
        let mut dwelling = pv_battery_dwelling(Some(0.0), zip_scale);
        install_zip_solver(&mut dwelling, 0.0, 1.0, 0.0);
        for step in 0..192 {
            let result = dwelling
                .step()
                .unwrap_or_else(|err| panic!("zip {zip_scale} step {step}: {err:?}"));
            assert!(
                result.net_electric_power_w >= -1e-6,
                "zip {zip_scale} step {step}: net {} W exports under strict zero-export",
                result.net_electric_power_w
            );
        }
    }
}

/// The AC battery's local service is bounded by the ZIP-adjusted net: under
/// a non-unity scale an explicit discharge setpoint must not export the
/// unscaled load it was allowed to serve.
#[test]
fn non_unity_zip_caps_ac_battery_discharge_at_metred_load() {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
    use hares_types::ControlSignal;

    for zip_scale in [0.9, 1.05] {
        let mut dwelling =
            build_zero_export_dwelling(&format!("non-unity-zip-battery-{zip_scale}"));
        install_zip_solver(&mut dwelling, 0.0, 1.0, 0.0);
        dwelling
            .set_grid_voltage(zip_scale)
            .expect("in-band voltage");
        add_constant_load(&mut dwelling, 2000.0);
        let config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            serde_json::from_value::<BatteryConfig>(serde_json::json!({
                "capacity_j": 36_000_000.0,
                "max_charge_w": 5000.0,
                "max_discharge_w": 5000.0,
                "initial_soc": 0.8,
                "initial_cell_temp_c": 20.0,
                "standby_power_w": 0.0,
                "bms_mode": "Manual"
            }))
            .expect("battery config"),
        )
        .expect("typed battery config");
        let mut battery = Battery::new(config.clone());
        battery
            .init(&config, &dwelling.latest_env().clone())
            .expect("init battery");
        dwelling
            .add_equipment(Box::new(battery))
            .expect("add battery");
        dwelling.apply_control(
            "Battery",
            ControlSignal::PowerSetpoint {
                active_power_w: -5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );

        let result = dwelling.step().expect("non-unity ZIP battery step");
        assert!(
            result.net_electric_power_w.abs() < 1e-6,
            "zip {zip_scale}: the discharge must serve exactly the metered load, \
             got a net of {} W instead of balancing the raw 2 kW port load at this scale",
            result.net_electric_power_w
        );
    }
}

/// Under a non-unity ZIP scale, strict zero-export holds in one pass and the
/// hybrid still charges from solar: the limit is met by serving the metered
/// load, not by needlessly zeroing the pack's solar charging.
#[test]
fn non_unity_zip_zero_export_keeps_solar_charging() {
    for zip_scale in [0.9, 1.05] {
        let mut dwelling = hybrid_dwelling(Some(0.0), 12_000.0);
        install_zip_solver(&mut dwelling, 0.0, 1.0, 0.0);
        dwelling
            .set_grid_voltage(zip_scale)
            .expect("in-band voltage");
        let mut solar_charge_seen = false;
        for step in 0..192 {
            let result = dwelling
                .step()
                .unwrap_or_else(|err| panic!("zip {zip_scale} step {step}: {err:?}"));
            assert!(
                result.net_electric_power_w >= -1e-6,
                "zip {zip_scale} step {step}: net {} W exports under strict zero-export",
                result.net_electric_power_w
            );
            let pv_to_battery_w = dwelling
                .equipment()
                .iter()
                .find(|equipment| equipment.descriptor().name == "Battery")
                .and_then(|equipment| equipment.telemetry().get("pv_to_battery_dc_kw"))
                .unwrap_or(0.0);
            solar_charge_seen |= pv_to_battery_w > 0.0;
        }
        assert!(
            solar_charge_seen,
            "zip {zip_scale}: the pack must still charge from solar under the site limit"
        );
    }
}

/// A DC-coupled hybrid battery runs the coordinated pipeline whenever it is
/// present, and strict zero-export holds across a full solar day and the
/// overnight storage discharge.
#[test]
fn hybrid_strict_zero_export_holds() {
    for capacity_w in [4000.0, 12000.0] {
        let mut dwelling = hybrid_dwelling(Some(0.0), capacity_w);
        for step in 0..192 {
            let result = dwelling
                .step()
                .unwrap_or_else(|err| panic!("capacity {capacity_w} step {step}: {err:?}"));
            assert!(
                result.net_electric_power_w >= -1e-6,
                "capacity {capacity_w} step {step}: net {} W exports",
                result.net_electric_power_w
            );
        }
    }
}

/// Every actor-backed external BMS mode receives each coordinated step's
/// prepared PV. The expected action also exercises solar-only charging,
/// scheduled dispatch, and active versus recursively delegated composite
/// modes. Manual remains actor-free and simply preserves external control.
#[test]
fn coordinated_hybrid_modes_preserve_dispatch_at_all_timesteps() {
    use hares_types::{
        BmsAction, BmsMode, BmsScheduleWindow, BmsTimeWindow, DayFilter, PriceSignal,
        StormWatchTrigger,
    };

    let self_consumption = |solar_only| BmsMode::SelfConsumption {
        min_soc: 0.1,
        max_soc: 1.0,
        solar_only_charging: solar_only,
        surplus_deadband_w: 0.0,
    };
    let cases = vec![
        ("self-consumption", self_consumption(true), 1.0, false),
        (
            "time-of-use",
            BmsMode::TimeOfUseOptimization {
                reserve_soc: 0.2,
                charge_threshold_percentile: 0.25,
                discharge_threshold_percentile: 0.75,
                solar_only_charging: true,
                price_deadband: 0.0,
                min_duration_steps: None,
            },
            1.0,
            false,
        ),
        (
            "backup-reserve",
            BmsMode::BackupReserve {
                target_soc: 1.0,
                charge_from_grid: false,
                charge_rate_fraction: 0.5,
                soc_deadband: 0.0,
            },
            1.0,
            false,
        ),
        (
            "scheduled",
            BmsMode::Scheduled {
                windows: vec![BmsScheduleWindow {
                    time_window: BmsTimeWindow {
                        day: DayFilter::Any,
                        start_minute: 0,
                        end_minute: 1440,
                    },
                    action: BmsAction::Charge { rate_fraction: 0.5 },
                }],
            },
            1.0,
            false,
        ),
        ("manual", BmsMode::Manual, 0.0, false),
        (
            "demand-response-delegated",
            BmsMode::DemandResponse {
                base_mode: Box::new(self_consumption(false)),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            },
            1.0,
            false,
        ),
        (
            "demand-response-active",
            BmsMode::DemandResponse {
                base_mode: Box::new(self_consumption(false)),
                dr_discharge_rate: 0.8,
                min_soc_during_dr: 0.1,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            },
            2.0,
            true,
        ),
        (
            "storm-watch-delegated",
            BmsMode::StormWatch {
                target_soc: 1.0,
                trigger: StormWatchTrigger::WeatherSignal {
                    wind_speed_threshold_m_s: 25.0,
                    wind_speed_deactivation_threshold_m_s: 20.0,
                },
                base_mode: Box::new(self_consumption(false)),
                min_duration_steps: None,
            },
            1.0,
            false,
        ),
        (
            "storm-watch-active",
            BmsMode::StormWatch {
                target_soc: 1.0,
                trigger: StormWatchTrigger::ManualEnable,
                base_mode: Box::new(self_consumption(false)),
                min_duration_steps: None,
            },
            5.0,
            false,
        ),
    ];

    for time_res_s in [60, 900] {
        for (label, mode, expected_action, high_price) in &cases {
            let overrides = serde_json::json!({
                "Battery": {"bms_mode": serde_json::to_value(mode).expect("serialize BMS mode")}
            });
            let mut dwelling = hybrid_dwelling_with_overrides_at(
                Some(0.0),
                12_000.0,
                time_res_s,
                overrides,
                "2023-01-01T10:00:00-07:00",
            );
            if *high_price {
                let tariff: hares_tariff::ElectricTariff = serde_json::from_str(
                    &include_str!("../../../tests/fixtures/golden/flat_tariff.json")
                        .replace(r#""mode": "None""#, r#""mode": {"FlatRate": 0.15}"#)
                        .replace(r#""value": 0.0"#, r#""value": 0.15"#),
                )
                .expect("flat tariff");
                dwelling
                    .set_tariff(tariff, chrono_tz::America::Denver)
                    .expect("attach tariff");
                dwelling.set_price_signal(PriceSignal {
                    electricity_price: Some(1.0),
                    export_price: Some(0.15),
                    ghg_intensity: None,
                });
            }
            for step_index in 0..2 {
                if *high_price && step_index == 1 {
                    dwelling.set_price_signal(PriceSignal {
                        electricity_price: Some(1.0),
                        export_price: Some(0.15),
                        ghg_intensity: None,
                    });
                }
                let result = dwelling.step().unwrap_or_else(|err| {
                    panic!("{label} at {time_res_s} s step {step_index}: {err:?}")
                });
                assert!(
                    result.net_electric_power_w >= -1e-6,
                    "{label} at {time_res_s} s step {step_index} exported {} W \
                     under strict zero-export",
                    result.net_electric_power_w
                );
                let telemetry = dwelling.telemetry().expect("dwelling telemetry");
                if *label == "manual" {
                    assert!(
                        !telemetry
                            .actor_telemetry
                            .contains_key("BatteryManagementActor:Battery"),
                        "Manual must not seed a management actor"
                    );
                    continue;
                }
                let actor = telemetry
                    .actor_telemetry
                    .get("BatteryManagementActor:Battery")
                    .expect("BMS actor telemetry");
                assert!(
                    actor.get("bms_pv_actual_kw").copied().unwrap_or(0.0) > 0.0,
                    "{label} at {time_res_s} s step {step_index} did not receive same-step PV"
                );
                if step_index == 1 {
                    if *high_price {
                        assert_eq!(
                            dwelling.latest_env().price_signal.electricity_price,
                            Some(1.0),
                            "the active demand-response decision requires its high price"
                        );
                    }
                    assert_eq!(
                        actor.get("bms_action").copied(),
                        Some(*expected_action),
                        "{label} at {time_res_s} s dispatched the wrong action once SOC was available: {actor:?}"
                    );
                }
            }
        }
    }
}

/// The BMS sees the full DC resource, including harvest above the shared
/// inverter's AC-deliverable ceiling that can still charge the pack.
#[test]
fn coordinated_bms_observes_hybrid_harvest_above_the_ac_cap() {
    let mut dwelling = hybrid_dwelling(Some(0.0), 12_000.0);

    dwelling.step().expect("coordinated hybrid step");

    let actor = dwelling
        .telemetry()
        .expect("dwelling telemetry")
        .actor_telemetry
        .get("BatteryManagementActor:Battery")
        .expect("BMS actor telemetry")
        .clone();
    let observed_pv_w = actor.get("bms_pv_actual_kw").copied().unwrap_or(0.0);
    assert!(
        observed_pv_w > 5000.0,
        "the 5 kW AC cap must not hide the larger DC resource from the BMS: {observed_pv_w} W"
    );
}

/// When the site budget curtails two standalone arrays, each receives the
/// same fraction of its own prepared AC availability rather than an equal
/// share or roster-order priority.
#[test]
fn multiple_pvs_share_site_budget_in_proportion_to_availability() {
    let overrides = serde_json::json!({
        "Battery": {"bms_mode": "Manual", "standby_power_w": 0.0}
    });
    let build = |limit_w: Option<f64>| {
        let mut dwelling = pv_battery_dwelling_with_overrides(limit_w, 1.0, overrides.clone());
        dwelling.apply_control(
            "Battery",
            hares_types::ControlSignal::SelfConsumption {
                enabled: false,
                solar_only_charging: false,
            },
        );
        dwelling
    };
    let mut dwelling = build(Some(500.0));
    let mut uncapped = build(None);
    let result = dwelling.step().expect("multi-PV coordinated step");
    uncapped.step().expect("uncapped multi-PV step");
    assert!(
        (result.net_electric_power_w + 500.0).abs() < 1e-6,
        "the site limit must bind: {} W",
        result.net_electric_power_w
    );

    let pv_ac = |dwelling: &Dwelling, name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == name)
            .map(|equipment| equipment.telemetry())
            .expect("PV telemetry")
            .get("ac_power_kw")
            .expect("PV AC power")
    };
    let mut availability_w = [0.0; 2];
    let mut delivered_w = [0.0; 2];
    for (index, name) in ["PV #1", "PV #2"].into_iter().enumerate() {
        availability_w[index] = pv_ac(&uncapped, name);
        delivered_w[index] = pv_ac(&dwelling, name);
    }
    assert!(availability_w.iter().all(|power| *power > 0.0));
    assert!(delivered_w.iter().all(|power| *power > 0.0));
    assert!(
        delivered_w
            .iter()
            .zip(availability_w)
            .all(|(delivered, available)| *delivered < available),
        "the site limit must curtail both arrays: delivered {delivered_w:?} vs availability \
         {availability_w:?}"
    );
    let expected_ratio = availability_w[0] / availability_w[1];
    let delivered_ratio = delivered_w[0] / delivered_w[1];
    assert!(
        (delivered_ratio - expected_ratio).abs() < 1e-9,
        "delivered ratio {delivered_ratio} must match prepared AC availability ratio \
         {expected_ratio}: delivered {delivered_w:?}, availability {availability_w:?}"
    );
}

/// An AC pack ahead of a hybrid in roster order absorbs that hybrid's
/// prepared surplus before the array has to curtail under strict zero-export.
#[test]
fn ac_battery_absorbs_a_later_hybrids_surplus_before_curtailment() {
    let mut dwelling = solar_only_ac_dwelling();
    add_hybrid_battery(
        &mut dwelling,
        "Hybrid",
        serde_json::json!({
            "SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 0.95,
                "solar_only_charging": true,
                "surplus_deadband_w": 0.0
            }
        }),
        0.95,
        0.95,
        12_000.0,
    );

    let result = dwelling.step().expect("mixed-storage coordinated step");

    let ac_charge_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("AC battery power");
    assert!(
        ac_charge_w > 100.0,
        "the earlier AC pack must absorb the later hybrid's surplus, got {ac_charge_w} W"
    );
    assert!(
        result.net_electric_power_w.abs() < 1e-6,
        "storage absorption must leave no export or import: {} W",
        result.net_electric_power_w
    );
}

/// A later hybrid's one-way grid-charging plan reserves its DC harvest for
/// its own pack. An earlier solar-only pack must not treat that harvest as
/// AC surplus and create additional grid charging.
#[test]
fn ac_battery_does_not_charge_from_pv_reserved_for_hybrid_pack() {
    use hares_types::ControlSignal;

    let mut dwelling = solar_only_ac_dwelling();
    add_hybrid_battery(
        &mut dwelling,
        "Hybrid",
        serde_json::json!("Manual"),
        0.2,
        0.95,
        2_000.0,
    );
    dwelling.apply_control(
        "Hybrid",
        ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    dwelling.step().expect("reserved-hybrid-PV step");

    let hybrid = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Hybrid")
        .expect("hybrid equipment");
    let telemetry = hybrid.telemetry();
    assert!(telemetry.get("pv_to_battery_dc_kw").unwrap_or(0.0) > 0.0);
    assert!(
        telemetry.get("grid_to_battery_kw").unwrap_or(0.0) > 0.0,
        "the fixture must exercise the one-way PV-plus-grid charge branch: {telemetry:?}"
    );
    let ac_power_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("AC battery power");
    assert!(
        ac_power_w <= 0.0,
        "the solar-only AC pack charged from PV already committed to the hybrid pack: {ac_power_w} W"
    );
}

/// An explicitly discharging hybrid does not reserve its DC harvest for the
/// pack. An earlier solar-only AC pack must see that solar instead of
/// discharging while the hybrid's array exports.
#[test]
fn ac_battery_sees_a_later_hybrids_pv_during_explicit_discharge() {
    use hares_types::ControlSignal;

    let mut dwelling = solar_only_ac_dwelling();
    add_hybrid_battery(
        &mut dwelling,
        "Hybrid",
        serde_json::json!("Manual"),
        0.8,
        0.95,
        12_000.0,
    );
    dwelling.apply_control(
        "Hybrid",
        ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let result = dwelling
        .step()
        .expect("explicit-discharge mixed-storage step");

    let ac_power_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("AC battery power");
    assert!(
        ac_power_w > 100.0,
        "the earlier AC pack must absorb the later hybrid's solar rather than discharge: {ac_power_w} W"
    );
    assert!(
        result.net_electric_power_w.abs() < 1e-6,
        "solar absorption must leave no import or export: {} W",
        result.net_electric_power_w
    );
}

/// A manually disconnected hybrid has no AC-deliverable availability for
/// other storage, even though its DC resource remains visible to its own BMS.
#[test]
fn disconnected_hybrid_does_not_supply_other_storage() {
    use hares_types::ControlSignal;

    let mut dwelling = solar_only_ac_dwelling();
    add_hybrid_battery(
        &mut dwelling,
        "Hybrid",
        serde_json::json!("Manual"),
        0.95,
        0.95,
        12_000.0,
    );
    dwelling.apply_control("Hybrid", ControlSignal::GridConnect { connected: false });

    let result = dwelling.step().expect("disconnected-hybrid step");

    let ac_power_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("AC battery power");
    assert!(
        ac_power_w <= 0.0,
        "the AC pack must not charge from a disconnected hybrid: {ac_power_w} W"
    );
    let hybrid_power_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Hybrid")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("hybrid power");
    assert_eq!(hybrid_power_w, 0.0);
    assert!(
        result.net_electric_power_w >= -1e-6,
        "strict zero-export must still hold within solver round-off: {} W (AC {ac_power_w} W, result {result:?})",
        result.net_electric_power_w
    );
}

/// With no declared site limit, a hybrid still selects the load-first
/// pipeline but must not impose an export ceiling on another battery.
#[test]
fn uncapped_hybrid_does_not_block_other_battery_discharge() {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
    use hares_types::ControlSignal;

    let mut dwelling = hybrid_dwelling(None, 4000.0);
    let config = EquipmentConfig::from_typed(
        "Battery2".to_string(),
        "Battery".to_string(),
        serde_json::from_value::<BatteryConfig>(serde_json::json!({
            "capacity_j": 36_000_000.0,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "initial_soc": 0.8,
            "initial_cell_temp_c": 20.0,
            "standby_power_w": 0.0,
            "bms_mode": "Manual"
        }))
        .expect("second battery config"),
    )
    .expect("typed second battery config");
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init second battery");
    dwelling
        .add_equipment(Box::new(battery))
        .expect("add second battery");
    dwelling.apply_control(
        "Battery2",
        ControlSignal::PowerSetpoint {
            active_power_w: -1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
    dwelling.step().expect("uncapped coordinated step");

    let battery_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery2")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("second battery power");
    assert!(
        battery_w <= -900.0,
        "an uncapped site must let the second battery discharge, got {battery_w} W"
    );
}

/// With no site limit, the hybrid still runs load-first: solar charging must
/// never coincide with grid imports to serve an active thermal HVAC load.
#[test]
fn uncapped_hybrid_does_not_charge_while_hvac_imports() {
    let mut overrides = self_consumption_overrides();
    // Exclude the pack's small auxiliary draw so the assertion isolates the
    // ordinary-load/HVAC ordering rather than the hybrid's own standby load.
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    let mut dwelling = hybrid_dwelling_with_overrides_at(
        None,
        12_000.0,
        900,
        overrides,
        "2023-01-01T10:00:00-07:00",
    );
    let mut saw_solar_charging_with_hvac = false;

    for step in 0..24 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("step {step}: {err:?}"));
        let pv_to_battery_w = dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == "Battery")
            .and_then(|equipment| equipment.telemetry().get("pv_to_battery_dc_kw"))
            .expect("hybrid PV-to-battery telemetry");
        let hvac_w = result.hvac_heating_w + result.hvac_cooling_w;
        if pv_to_battery_w > 0.0 {
            assert!(
                result.net_electric_power_w <= 1e-6,
                "step {step}: solar charged the pack by {pv_to_battery_w} W while \
                 the site imported {} W with HVAC delivery {hvac_w} W",
                result.net_electric_power_w
            );
        }
        saw_solar_charging_with_hvac |= pv_to_battery_w > 0.0 && hvac_w > 0.0;
    }

    assert!(
        saw_solar_charging_with_hvac,
        "the fixture must exercise simultaneous solar charging and active HVAC"
    );
}

struct ManualEvDriver;

impl hares_core::actor::Actor for ManualEvDriver {
    fn name(&self) -> &str {
        "EvDriver:EV"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _out: &mut Vec<hares_control::DispatchRequest>,
    ) {
    }
}

fn solar_only_ac_dwelling() -> Dwelling {
    let mut overrides = self_consumption_overrides();
    overrides["Battery"]["bms_mode"]["SelfConsumption"]["solar_only_charging"] =
        serde_json::json!(true);
    overrides["Battery"]["initial_soc"] = serde_json::json!(0.2);
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    let mut dwelling = pv_battery_dwelling_with_overrides_and_warmup(
        Some(0.0),
        1.0,
        overrides,
        hares_input::Warmup::Disabled,
    );
    for name in ["PV #1", "PV #2"] {
        dwelling
            .remove_equipment(name)
            .expect("remove standalone PV");
    }
    dwelling
}

fn add_hybrid_battery(
    dwelling: &mut Dwelling,
    name: &str,
    bms_mode: serde_json::Value,
    initial_soc: f64,
    max_soc: f64,
    dc_pv_capacity_w: f64,
) {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};

    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Battery".to_string(),
        serde_json::from_value::<BatteryConfig>(serde_json::json!({
            "capacity_j": 36_000_000.0,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "initial_soc": initial_soc,
            "max_soc": max_soc,
            "initial_cell_temp_c": 20.0,
            "standby_power_w": 0.0,
            "dc_pv": {
                "capacity_w": dc_pv_capacity_w,
                "tilt_deg": 20.0,
                "azimuth_deg": 180.0
            },
            "inverter_ac_limit_w": 5000.0,
            "bms_mode": bms_mode
        }))
        .expect("hybrid config"),
    )
    .expect("typed hybrid config");
    let mut hybrid = Battery::new(config.clone());
    hybrid
        .init(&config, &dwelling.latest_env().clone())
        .expect("init hybrid");
    dwelling
        .add_equipment(Box::new(hybrid))
        .expect("add hybrid after the AC pack");
}

fn add_charging_ev(dwelling: &mut Dwelling, power_w: f64) {
    use hares_equipment::ev::Ev;
    use hares_equipment::{Equipment, EquipmentConfig, EvConfig};
    use hares_types::ControlSignal;

    let config = EquipmentConfig::from_typed(
        "EV".to_string(),
        "EV".to_string(),
        serde_json::from_value::<EvConfig>(serde_json::json!({
            "capacity_j": 28_800_000.0,
            "max_charging_power_w": 7200.0,
            "initial_soc": 0.2,
            "battery_temp_c": 20.0,
            "heater_power_w": 0.0
        }))
        .expect("EV config"),
    )
    .expect("typed EV config");
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &dwelling.latest_env().clone())
        .expect("init EV");
    dwelling
        .add_equipment_with_actors(Box::new(ev), vec![Box::new(ManualEvDriver)])
        .expect("add charging EV with manual driver");
    dwelling.apply_control(
        "EV",
        ControlSignal::PowerSetpoint {
            active_power_w: power_w,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

/// Strict zero-export caps a generator's total output at the ordinary load
/// it can serve, rather than allowing its larger explicit setpoint to export.
#[test]
fn zero_export_generator_serves_only_local_load_through_dwelling() {
    use hares_equipment::generator::{Generator, GeneratorConfig, GeneratorKind};
    use hares_equipment::{Equipment, EquipmentConfig};
    use hares_types::ControlSignal;

    let mut dwelling = build_zero_export_dwelling("zero-export-generator-local-load");
    add_constant_load(&mut dwelling, 2000.0);
    let config = EquipmentConfig::from_typed(
        "Generator".to_string(),
        "Gas Generator".to_string(),
        serde_json::from_value::<GeneratorConfig>(serde_json::json!({
            "rated_power_w": 6000.0,
            "fuel_type": "Gas",
            "eta_electric": 0.35,
            "efficiency_type": "constant",
            "delta_w_per_s": 100000.0
        }))
        .expect("generator config"),
    )
    .expect("typed generator config");
    let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
    generator
        .init(&config, &dwelling.latest_env().clone())
        .expect("init generator");
    dwelling
        .add_equipment(Box::new(generator))
        .expect("add generator");
    dwelling.apply_control(
        "Generator",
        ControlSignal::PowerSetpoint {
            active_power_w: 6000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let result = dwelling.step().expect("zero-export generator step");
    assert_eq!(result.net_electric_power_w, 0.0);
    let generator_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Generator")
        .and_then(|equipment| equipment.telemetry().get("electric_output_kw"))
        .expect("generator power");
    assert_eq!(generator_w, 2000.0);
}

/// Strict zero-export caps only the V2G export leg: the vehicle still
/// serves the ordinary load committed before the storage phase.
#[test]
fn zero_export_v2g_serves_local_load_through_dwelling() {
    use hares_equipment::ev::Ev;
    use hares_equipment::{Equipment, EquipmentConfig, EvConfig};
    use hares_types::ControlSignal;

    let mut dwelling = build_zero_export_dwelling("zero-export-v2g-local-load");
    add_constant_load(&mut dwelling, 2000.0);
    let config = EquipmentConfig::from_typed(
        "EV".to_string(),
        "EV".to_string(),
        serde_json::from_value::<EvConfig>(serde_json::json!({
            "capacity_j": 28_800_000.0,
            "max_charging_power_w": 7200.0,
            "initial_soc": 0.8,
            "battery_temp_c": 20.0,
            "heater_power_w": 0.0,
            "v2g_enabled": true,
            "v2g_soc_reserve": 0.2,
            "v2g_max_discharge_w": 5000.0
        }))
        .expect("EV config"),
    )
    .expect("typed EV config");
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &dwelling.latest_env().clone())
        .expect("init EV");
    dwelling
        .add_equipment_with_actors(Box::new(ev), vec![Box::new(ManualEvDriver)])
        .expect("add EV with manual driver");
    dwelling.apply_control(
        "EV",
        ControlSignal::PowerSetpoint {
            active_power_w: -4000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let result = dwelling.step().expect("zero-export V2G step");
    assert_eq!(
        result.net_electric_power_w, 0.0,
        "2 kW of V2G serves the 2 kW load with no grid export"
    );
    let ev_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "EV")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("EV power");
    assert_eq!(ev_w, -2000.0);
}

/// A charging EV steps with the ordinary loads and can still consume the
/// prepared standalone-PV surplus while the utility is out.
#[test]
fn islanded_charging_ev_uses_prepared_pv_surplus() {
    use hares_types::EndUse;

    let mut overrides = self_consumption_overrides();
    overrides["Battery"]["bms_mode"]["SelfConsumption"]["solar_only_charging"] =
        serde_json::json!(true);
    overrides["Battery"]["initial_soc"] = serde_json::json!(0.2);
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    overrides["Battery"]["grid_forming"] = serde_json::json!(true);
    overrides["PV"] = serde_json::json!({"capacity_w": 12_000.0});
    let mut dwelling = pv_battery_dwelling_with_overrides_and_warmup(
        Some(0.0),
        1.0,
        overrides,
        hares_input::Warmup::Disabled,
    );
    add_charging_ev(&mut dwelling, 5000.0);
    dwelling.set_grid_voltage(0.0).expect("utility outage");

    // Island formation lags the first outage step by one interval; the
    // second step runs with the battery-held bus energized.
    dwelling.step().expect("outage onset step");
    let result = dwelling.step().expect("islanded charging-EV step");

    let ev_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "EV")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("EV power");
    let pv_w = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.descriptor().end_use == EndUse::PV)
        .filter_map(|equipment| equipment.telemetry().get("ac_power_kw"))
        .sum::<f64>();
    let battery_w = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .and_then(|equipment| equipment.telemetry().get("active_power_kw"))
        .expect("battery power");
    assert_eq!(
        ev_w,
        5000.0,
        "grid {:?}, PV {pv_w} W, battery {battery_w} W, result {result:?}",
        dwelling.latest_env().grid
    );
    assert!(
        result.net_electric_power_w.abs() < 1e-6,
        "prepared PV covers the ordinary loads, EV and remaining storage: {} W",
        result.net_electric_power_w
    );
}

struct CurrentLoadObserver {
    observed_loads_w: Arc<Mutex<Vec<f64>>>,
}

impl hares_core::actor::Actor for CurrentLoadObserver {
    fn name(&self) -> &str {
        "current-load-observer"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _out: &mut Vec<hares_control::DispatchRequest>,
    ) {
    }

    fn adjust_for_pv(
        &mut self,
        _pv_w: f64,
        env: &hares_types::EnvironmentState,
        _out: &mut Vec<hares_control::DispatchRequest>,
    ) {
        self.observed_loads_w
            .lock()
            .expect("load observations lock")
            .push(env.electrical.base_load_w);
    }
}

/// Same-step BMS re-evaluation sees the ordinary load committed earlier in
/// the coordinated pipeline, not the prior step's electrical summary.
#[test]
fn coordinated_bms_reevaluation_reads_current_step_load() {
    let mut dwelling = build_zero_export_dwelling("coordinated-current-load");
    add_constant_load(&mut dwelling, 2000.0);

    let observed_loads_w = Arc::new(Mutex::new(Vec::new()));
    dwelling
        .add_actor(Box::new(CurrentLoadObserver {
            observed_loads_w: Arc::clone(&observed_loads_w),
        }))
        .expect("add load observer");
    dwelling.step().expect("coordinated step");

    assert_eq!(
        *observed_loads_w.lock().expect("load observations lock"),
        [2000.0],
        "the re-evaluation must read the load committed in this step"
    );
    assert_eq!(
        dwelling.latest_env().electrical.base_load_w,
        0.0,
        "the public electrical summary remains the documented prior-step summary"
    );
}

/// A charging EV is an ordinary load, so the same-step BMS observation
/// includes its demand before any storage dispatch is re-evaluated.
#[test]
fn coordinated_bms_reevaluation_reads_charging_ev_load() {
    let mut dwelling = build_zero_export_dwelling("coordinated-charging-ev-load");
    add_constant_load(&mut dwelling, 2000.0);
    add_charging_ev(&mut dwelling, 5000.0);
    let observed_loads_w = Arc::new(Mutex::new(Vec::new()));
    dwelling
        .add_actor(Box::new(CurrentLoadObserver {
            observed_loads_w: Arc::clone(&observed_loads_w),
        }))
        .expect("add load observer");

    let result = dwelling.step().expect("coordinated charging-EV step");

    assert_eq!(
        *observed_loads_w.lock().expect("load observations lock"),
        [7000.0],
        "the BMS must see the 2 kW ordinary load plus the EV's 5 kW charging demand"
    );
    assert_eq!(result.net_electric_power_w, 7000.0);
}

/// A non-zero site limit binds exactly: the coordinated pipeline exports up
/// to the limit and no further, and the hybrid's own DC PV is what reaches
/// the grid (solar priority over battery discharge).
#[test]
fn hybrid_exports_up_to_the_site_limit() {
    let limit_w = 3_000.0;
    let mut dwelling = hybrid_dwelling(Some(limit_w), 12_000.0);
    let mut min_net_w = f64::INFINITY;
    let mut pv_to_grid_seen = false;
    for step in 0..24 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("step {step}: {err:?}"));
        min_net_w = min_net_w.min(result.net_electric_power_w);
        assert!(
            result.net_electric_power_w >= -limit_w - 1e-6,
            "step {step}: net {} W exceeds the {} W site limit",
            result.net_electric_power_w,
            limit_w
        );
        for eq in dwelling.equipment() {
            if eq.descriptor().name == "Battery"
                && eq.telemetry().get("pv_to_grid_kw").unwrap_or(0.0) > 0.0
            {
                pv_to_grid_seen = true;
            }
        }
    }
    assert!(
        min_net_w <= -limit_w + 100.0,
        "the site limit should bind near-exactly: min net {min_net_w} W against {limit_w} W"
    );
    assert!(
        pv_to_grid_seen,
        "the hybrid's DC PV should reach the grid within the limit"
    );
}

/// An EV whose setpoint is flipped during `Actor::adjust_for_pv` between the
/// ordinary-loads phase and the storage phase must still step exactly once
/// with coherent SOC and electrical balance in both directions
/// (charge-to-discharge and discharge-to-charge).
#[test]
fn ev_classification_snapshot_prevents_double_or_skipped_step_when_actor_flips_setpoint() {
    use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
    use hares_equipment::ev::Ev;
    use hares_equipment::{Equipment, EquipmentConfig, EvConfig};
    use hares_types::ControlSignal;
    use std::sync::{Arc, Mutex};

    struct ManualEvDriver;
    impl hares_core::actor::Actor for ManualEvDriver {
        fn name(&self) -> &str {
            "EvDriver:EV"
        }
        fn output_variables(&self) -> &[hares_types::TelemetryField] {
            &[]
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<DispatchRequest>,
        ) {
        }
    }

    struct FlipEvSetpoint {
        fired: Arc<Mutex<usize>>,
        to_w: f64,
    }
    impl hares_core::actor::Actor for FlipEvSetpoint {
        fn name(&self) -> &str {
            "flip-ev-setpoint"
        }
        fn output_variables(&self) -> &[hares_types::TelemetryField] {
            &[]
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<DispatchRequest>,
        ) {
        }
        fn adjust_for_pv(
            &mut self,
            _pv_w: f64,
            _env: &hares_types::EnvironmentState,
            out: &mut Vec<DispatchRequest>,
        ) {
            *self.fired.lock().expect("fired lock") += 1;
            out.push(DispatchRequest {
                target: DispatchTarget::ByName(Arc::from("EV")),
                signal: ControlSignal::PowerSetpoint {
                    active_power_w: self.to_w,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                priority: PriorityTier::UserOverride,
            });
        }
    }

    let build = |tag: &str, initial_setpoint_w: f64, flip_to_w: Option<f64>| {
        let mut dwelling = build_zero_export_dwelling(tag);
        let config = EquipmentConfig::from_typed(
            "EV".to_string(),
            "EV".to_string(),
            serde_json::from_value::<EvConfig>(serde_json::json!({
                "capacity_j": 28_800_000.0,
                "max_charging_power_w": 7200.0,
                "initial_soc": 0.5,
                "battery_temp_c": 20.0,
                "heater_power_w": 0.0,
                "v2g_enabled": true,
                "v2g_soc_reserve": 0.1,
                "v2g_max_discharge_w": 7200.0
            }))
            .expect("EV config"),
        )
        .expect("typed EV config");
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &dwelling.latest_env().clone())
            .expect("init EV");
        dwelling
            .add_equipment_with_actors(Box::new(ev), vec![Box::new(ManualEvDriver)])
            .expect("add EV");
        dwelling.apply_control(
            "EV",
            ControlSignal::PowerSetpoint {
                active_power_w: initial_setpoint_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );
        let fired = Arc::new(Mutex::new(0usize));
        if let Some(to_w) = flip_to_w {
            dwelling
                .add_actor(Box::new(FlipEvSetpoint {
                    fired: Arc::clone(&fired),
                    to_w,
                }))
                .expect("add flip actor");
        }
        (dwelling, fired)
    };
    let ev_soc = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == "EV")
            .and_then(|e| e.telemetry().get("soc"))
            .expect("EV soc")
    };

    // Direction 1: charge -> discharge mid-step. The EV is classified once as
    // an ordinary load before Phase 2, commits its single charge step, and is
    // NOT stepped a second time in Phase 4 despite adjust_for_pv flipping its
    // setpoint to -5000 W.
    let (mut baseline, _) = build("ev-snap-baseline", 5000.0, None);
    let soc_before = ev_soc(&baseline);
    let base_res = baseline.step().expect("baseline charge step");
    let soc_charge_only = ev_soc(&baseline);
    assert!(
        soc_charge_only > soc_before + 0.005,
        "baseline 5 kW charge over 60 s must raise SOC: {soc_before} -> {soc_charge_only}"
    );

    let (mut charge_to_discharge, fired) = build("ev-snap-c2d", 5000.0, Some(-5000.0));
    let c2d_res = charge_to_discharge
        .step()
        .expect("charge-to-discharge step must succeed with a single commit");
    assert_eq!(*fired.lock().expect("fired lock"), 1);
    assert!(
        (ev_soc(&charge_to_discharge) - soc_charge_only).abs() < 1e-12,
        "charge-to-discharge EV must commit exactly once as the Phase 2 ordinary load: {} vs {}",
        ev_soc(&charge_to_discharge),
        soc_charge_only
    );
    assert!(
        (c2d_res.net_electric_power_w - base_res.net_electric_power_w).abs() < 1e-9,
        "port power must match the single charge commit: {} vs {}",
        c2d_res.net_electric_power_w,
        base_res.net_electric_power_w
    );

    // Direction 2: discharge -> charge mid-step. The EV is classified once as
    // storage before Phase 2, skipped in Phase 2, and steps once in Phase 4
    // (honoring the new +5000 W charge setpoint rather than being skipped in
    // both phases).
    let (mut discharge_to_charge, fired_rev) = build("ev-snap-d2c", -5000.0, Some(5000.0));
    let d2c_res = discharge_to_charge
        .step()
        .expect("discharge-to-charge step must succeed with a single commit");
    assert_eq!(*fired_rev.lock().expect("fired lock"), 1);
    assert!(
        (ev_soc(&discharge_to_charge) - soc_charge_only).abs() < 1e-12,
        "discharge-to-charge EV must commit once in Phase 4 with the flipped charge command: {} vs {}",
        ev_soc(&discharge_to_charge),
        soc_charge_only
    );
    assert!(
        (d2c_res.net_electric_power_w - base_res.net_electric_power_w).abs() < 1e-9,
        "port power must match the single charge commit: {} vs {}",
        d2c_res.net_electric_power_w,
        base_res.net_electric_power_w
    );
}

/// Under a binding site export limit with both PV and a fossil generator
/// competing for export headroom, solar takes priority: PV runs uncurtailed
/// and the generator receives only the remaining budget (or zero when PV
/// alone fills the site budget).
#[test]
fn solar_takes_priority_over_fossil_generator_under_site_export_limit() {
    use hares_equipment::generator::{Generator, GeneratorConfig, GeneratorKind};
    use hares_equipment::{Equipment, EquipmentConfig};
    use hares_types::ControlSignal;

    // First measure uncapped PV AC output at this noon step so we can choose
    // site budgets that exercise both partial-remainder and zero-remainder
    // generator allocation cleanly.
    let mut baseline = pv_battery_dwelling_with_overrides(
        None,
        1.0,
        serde_json::json!({"Battery": {"bms_mode": "Manual", "standby_power_w": 0.0}}),
    );
    baseline.apply_control(
        "Battery",
        ControlSignal::SelfConsumption {
            enabled: false,
            solar_only_charging: false,
        },
    );
    baseline.step().expect("uncapped PV step");
    let total_pv_ac_w: f64 = baseline
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .map(|eq| eq.telemetry().get("ac_power_kw").expect("PV ac_power_kw"))
        .sum();
    assert!(
        total_pv_ac_w > 1_000.0,
        "fixture must provide substantial daytime PV: {total_pv_ac_w} W"
    );

    let add_generator = |dwelling: &mut Dwelling, setpoint_w: f64| {
        let config = EquipmentConfig::from_typed(
            "Generator".to_string(),
            "Gas Generator".to_string(),
            serde_json::from_value::<GeneratorConfig>(serde_json::json!({
                "rated_power_w": 6000.0,
                "fuel_type": "Gas",
                "eta_electric": 0.35,
                "efficiency_type": "constant",
                "delta_w_per_s": 100000.0
            }))
            .expect("generator config"),
        )
        .expect("typed generator config");
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator
            .init(&config, &dwelling.latest_env().clone())
            .expect("init generator");
        dwelling
            .add_equipment(Box::new(generator))
            .expect("add generator");
        dwelling.apply_control(
            "Generator",
            ControlSignal::PowerSetpoint {
                active_power_w: setpoint_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );
    };

    // Case 1: Site export limit allows full PV plus a 1000 W remainder, while
    // the generator asks for 6000 W (generator-first ordering would burn full
    // fuel and curtail PV). Solar must run uncurtailed and the generator must
    // take only the remaining budget.
    let remainder_w = 1_000.0;
    let limit_with_remainder_w = total_pv_ac_w + remainder_w;
    let mut dwelling = pv_battery_dwelling_with_overrides(
        Some(limit_with_remainder_w),
        1.0,
        serde_json::json!({"Battery": {"bms_mode": "Manual", "standby_power_w": 0.0}}),
    );
    dwelling.apply_control(
        "Battery",
        ControlSignal::SelfConsumption {
            enabled: false,
            solar_only_charging: false,
        },
    );
    add_generator(&mut dwelling, 6_000.0);

    let result = dwelling
        .step()
        .expect("solar-priority partial-remainder step");
    assert!(
        result.net_electric_power_w >= -limit_with_remainder_w - 1e-6,
        "site export invariant violated: {} W vs -{} W",
        result.net_electric_power_w,
        limit_with_remainder_w
    );
    let pv_delivered_w: f64 = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .map(|eq| eq.telemetry().get("ac_power_kw").expect("PV ac_power_kw"))
        .sum();
    let pv_curtailed_w: f64 = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .map(|eq| eq.telemetry().get("curtailment_kw").unwrap_or(0.0))
        .sum();
    let generator_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Generator")
        .and_then(|eq| eq.telemetry().get("electric_output_kw"))
        .expect("generator electric output");

    assert!(
        (pv_delivered_w - total_pv_ac_w).abs() < 1e-6,
        "PV must run uncurtailed ahead of the generator: delivered {pv_delivered_w} W vs available {total_pv_ac_w} W"
    );
    assert!(
        pv_curtailed_w.abs() < 1e-6,
        "PV must not curtail while a fossil generator is dispatching: {pv_curtailed_w} W"
    );
    assert!(
        generator_w > 0.0 && generator_w < 6_000.0,
        "generator must fill only the remaining site budget, not its full 6 kW setpoint: {generator_w} W"
    );
    assert!(
        (result.net_electric_power_w + limit_with_remainder_w).abs() < 1e-6,
        "combined PV + remaining generator output should bind at the site export limit: {} W vs -{} W",
        result.net_electric_power_w,
        limit_with_remainder_w
    );

    // Case 2: Site export limit is tighter than available PV alone (500 W).
    // PV consumes the entire budget and the generator produces 0 W.
    let tight_limit_w = 500.0;
    let mut tight = pv_battery_dwelling_with_overrides(
        Some(tight_limit_w),
        1.0,
        serde_json::json!({"Battery": {"bms_mode": "Manual", "standby_power_w": 0.0}}),
    );
    tight.apply_control(
        "Battery",
        ControlSignal::SelfConsumption {
            enabled: false,
            solar_only_charging: false,
        },
    );
    add_generator(&mut tight, 6_000.0);

    let tight_res = tight.step().expect("solar-priority tight-limit step");
    assert!(
        tight_res.net_electric_power_w >= -tight_limit_w - 1e-6,
        "tight site export invariant violated: {} W",
        tight_res.net_electric_power_w
    );
    let tight_pv_w: f64 = tight
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .map(|eq| {
            eq.telemetry()
                .get("ac_power_kw")
                .expect("tight PV ac_power_kw")
        })
        .sum();
    let tight_gen_w = tight
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Generator")
        .and_then(|eq| eq.telemetry().get("electric_output_kw"))
        .expect("tight generator output");
    assert!(
        (tight_res.net_electric_power_w + tight_limit_w).abs() < 1e-6,
        "tight PV-only export should bind at the site export limit: {} W vs -{} W",
        tight_res.net_electric_power_w,
        tight_limit_w
    );
    assert!(
        tight_pv_w >= tight_limit_w - 1e-6 && tight_pv_w < total_pv_ac_w,
        "PV must fill the site budget plus local load rather than curtailing to zero: {tight_pv_w} W"
    );
    assert_eq!(
        tight_gen_w, 0.0,
        "generator must receive 0 W when solar already fills the entire site budget"
    );
}

/// A `BackupReserve` BMS charge-rate fraction caps only battery pack charging
/// on a DC-coupled hybrid without restricting shared-inverter PV load service
/// or export, while a genuine operator `PowerLimit` still constrains the
/// shared AC inverter and books the excess to curtailment.
#[test]
fn backup_reserve_charge_cap_limits_hybrid_pack_without_curtailing_pv() {
    use hares_types::{BmsMode, ControlSignal};

    let max_charge_w = 5_000.0;
    let charge_rate_fraction = 0.25;
    let charge_cap_w = charge_rate_fraction * max_charge_w;
    let charge_eff = 0.97;
    let dc_dc_eff = 0.98;
    let inv_eff = 0.97;
    let mode = BmsMode::BackupReserve {
        target_soc: 0.85,
        charge_from_grid: true,
        charge_rate_fraction,
        soc_deadband: 0.0,
    };
    let overrides = serde_json::json!({
        "Battery": {
            "bms_mode": serde_json::to_value(&mode).expect("serialize BackupReserve"),
            "max_charge_w": max_charge_w,
            "max_discharge_w": 5_000.0,
            "initial_soc": 0.4,
            "min_soc": 0.15,
            "max_soc": 0.95,
            "initial_cell_temp_c": 25.0,
            "standby_power_w": 0.0,
            "inverter_efficiency": inv_eff,
            "charge_efficiency": charge_eff,
            "discharge_efficiency": inv_eff,
            "dc_dc_efficiency": dc_dc_eff
        }
    });

    // Unconstrained site export at summer midday with zero warmup so the pack
    // starts at initial_soc = 0.4 (below target_soc = 0.85) and PV harvest
    // exceeds the 1.25 kW pack charge cap, serving local load and exporting.
    let root = repo_root();
    let mut full_overrides = overrides;
    full_overrides["Battery"]["dc_pv"] = serde_json::json!({
        "capacity_w": 6_000.0,
        "tilt_deg": 20.0,
        "azimuth_deg": 180.0
    });
    full_overrides["Battery"]["inverter_ac_limit_w"] = serde_json::json!(5_000.0);
    let mut sim = site_limit_sim_config(None, 1.0);
    sim.warmup = hares_input::Warmup::Disabled;
    sim.start_time =
        chrono::DateTime::parse_from_rfc3339("2023-06-01T12:00:00-07:00").expect("start time");
    sim.time_res = chrono::Duration::seconds(900);
    let mut dwelling = Dwelling::from_config(hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-battery.xml"),
        ),
        schedule: Some(hares_input::InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: hares_input::DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: hares_core::DwellingSettings::new(sim, Some(full_overrides), 0, None),
        zone_manifest: None,
    })
    .expect("the hybrid dwelling builds");

    // Step 0 seeds equipment_core SOC; step 1 runs BackupReserve with the
    // 0.25 charge-rate fraction active.
    dwelling.step().expect("seed step");
    dwelling.step().expect("backup reserve step");

    assert_eq!(
        dwelling.health().rejected_control_signals,
        0,
        "BackupReserve signals must apply cleanly without rejection"
    );
    let actor_tel = dwelling
        .telemetry()
        .expect("dwelling telemetry")
        .actor_telemetry
        .get("BatteryManagementActor:Battery")
        .expect("BMS actor telemetry")
        .clone();
    assert_eq!(
        actor_tel.get("bms_action").copied(),
        Some(1.0),
        "BMS must be in backup:charge action: {actor_tel:?}"
    );

    let bat = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("hybrid battery");
    let dc_avail = bat
        .telemetry()
        .get("dc_available_kw")
        .expect("dc_available");
    let pv_to_load = bat.telemetry().get("pv_to_load_kw").expect("pv_to_load");
    let pv_to_pack = bat
        .telemetry()
        .get("pv_to_battery_dc_kw")
        .expect("pv_to_pack");
    let pv_to_grid = bat.telemetry().get("pv_to_grid_kw").expect("pv_to_grid");
    let curtail = bat.telemetry().get("curtailment_kw").expect("curtailment");
    let active_w = bat.telemetry().get("active_power_kw").expect("active");

    let expected_pack_dc_w = charge_cap_w * charge_eff / dc_dc_eff;
    assert!(
        dc_avail > expected_pack_dc_w + 2_000.0,
        "fixture must deliver harvest well above the charge cap: {dc_avail} W vs {expected_pack_dc_w} W"
    );
    assert!(
        (pv_to_pack - expected_pack_dc_w).abs() < 15.0,
        "BackupReserve must cap pack charging near {expected_pack_dc_w} W DC, got {pv_to_pack} W DC \
         (dc_avail={dc_avail}, pv_to_load={pv_to_load}, pv_to_grid={pv_to_grid}, active_w={active_w}, \
         soc={:?}, grid_to_batt={:?}, cell_temp_c={:?})",
        bat.telemetry().get("soc"),
        bat.telemetry().get("grid_to_battery_kw"),
        bat.telemetry().get("cell_temp_c"),
    );
    assert!(
        pv_to_load > 0.0 && pv_to_grid > 0.0,
        "integrated PV must still serve local load ({pv_to_load} W DC) and export ({pv_to_grid} W DC)"
    );
    assert!(
        -active_w > charge_cap_w + 500.0,
        "shared inverter AC injection ({} W) must exceed the {charge_cap_w} W pack charge cap",
        -active_w
    );
    assert_eq!(
        curtail, 0.0,
        "BackupReserve charge-rate cap must not book integrated PV as operator curtailment"
    );

    // Now apply a genuine operator PowerLimit below the delivered AC output:
    // the shared AC inverter must honor it and book the excess PV to curtailment.
    let operator_limit_w = 1_000.0;
    dwelling.apply_control(
        "Battery",
        ControlSignal::PowerLimit {
            max_power_w: operator_limit_w,
            ramp_rate_w_per_s: None,
        },
    );
    dwelling.step().expect("operator power limit step");

    let bat_limited = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("hybrid battery");
    let limited_active_w = bat_limited
        .telemetry()
        .get("active_power_kw")
        .expect("limited active");
    let limited_curtail = bat_limited
        .telemetry()
        .get("curtailment_kw")
        .expect("limited curtail");
    let limited_pack_dc = bat_limited
        .telemetry()
        .get("pv_to_battery_dc_kw")
        .expect("limited pack");
    assert!(
        (limited_active_w + operator_limit_w).abs() < 1e-6,
        "operator PowerLimit must cap shared inverter AC output at {operator_limit_w} W, got {limited_active_w} W"
    );
    assert!(
        limited_curtail > 0.0,
        "operator PowerLimit must book blocked PV delivery to curtailment"
    );
    assert!(
        (limited_pack_dc - expected_pack_dc_w).abs() < 15.0,
        "pack charge cap ({expected_pack_dc_w} W DC) must remain orthogonal to operator AC PowerLimit, got {limited_pack_dc} W DC"
    );
}

fn project_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A base.xml copy with the given `<ElectricPanel>` markup injected into its
/// `<Systems>` block, built through the production config path.
fn hpxml_panel_config(
    dir: &Path,
    panels: &str,
    service: Option<ElectricalService>,
) -> DwellingConfig {
    let base =
        fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let xml = if panels.is_empty() {
        base
    } else {
        let block = format!("<ElectricPanels>{panels}</ElectricPanels>");
        let edited = base.replacen("</Systems>", &format!("{block}\n      </Systems>"), 1);
        assert_ne!(edited, base, "base.xml carries the </Systems> anchor");
        edited
    };
    let hpxml_path = dir.join("home.xml");
    fs::write(&hpxml_path, xml).expect("the edited HPXML writes");
    let mut sim = SimulationConfig::from_toml(
        "start_time = \"2024-06-15T12:00:00Z\"\nduration = 600\ntime_res = 60\nwarmup = \"disabled\"\n",
    )
    .expect("the sim config parses");
    sim.grid.service = service;
    DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, None, 1, None),
        zone_manifest: None,
    }
}

fn panel_xml(id: &str, voltage_v: u32, rating: &str) -> String {
    format!(
        "<ElectricPanel><SystemIdentifier id='{id}'/>\
         <Voltage>{voltage_v}</Voltage>\
         <MaxCurrentRating>{rating}</MaxCurrentRating></ElectricPanel>"
    )
}

#[test]
fn hpxml_panel_rating_resolves_the_dwelling_service_and_resolved_model() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = hpxml_panel_config(dir.path(), &panel_xml("ElectricPanel1", 240, "200.0"), None);
    let dwelling = Dwelling::from_config(config).expect("dwelling builds");

    let expected = ElectricalService {
        main_breaker_a: Some(200),
        busbar_rating_a: None,
        ..ElectricalService::north_america_split_phase()
    };
    assert_eq!(dwelling.electrical_service(), expected);
    assert_eq!(dwelling.resolved_model().electrical_service, expected);
    assert_eq!(
        dwelling.sim_config().grid.service,
        None,
        "the launch config's declared service stays untouched"
    );
    // An unconfigured config-level read still reports the preset, proving the
    // HPXML panel never rewrites launch provenance.
    assert_eq!(
        dwelling.sim_config().grid.resolved_service(),
        ElectricalService::north_america_split_phase()
    );
}

#[test]
fn hpxml_120v_panel_resolves_a_single_phase_nec_service_without_a_busbar() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = hpxml_panel_config(dir.path(), &panel_xml("Panel120", 120, "125.0"), None);
    let dwelling = Dwelling::from_config(config).expect("dwelling builds");

    assert_eq!(
        dwelling.electrical_service(),
        ElectricalService {
            phase: ServicePhase::SinglePhase,
            line_to_neutral_v: 120.0,
            line_to_line_v: None,
            standard: ElectricalStandard::Nec,
            busbar_rule: BusbarRule::Nec120PercentOppositeEnds,
            main_breaker_a: Some(125),
            busbar_rating_a: None,
        }
    );
}

#[test]
fn absent_or_unrated_hpxml_panels_leave_the_main_breaker_unset() {
    let dir_absent = tempfile::tempdir().expect("temp dir");
    let absent = Dwelling::from_config(hpxml_panel_config(dir_absent.path(), "", None))
        .expect("dwelling builds");
    assert_eq!(
        absent.electrical_service(),
        ElectricalService::north_america_split_phase()
    );

    let dir_unrated = tempfile::tempdir().expect("temp dir");
    let unrated = Dwelling::from_config(hpxml_panel_config(
        dir_unrated.path(),
        "<ElectricPanel><SystemIdentifier id='PanelNoRating'/>\
         <Voltage>240</Voltage></ElectricPanel>",
        None,
    ))
    .expect("dwelling builds");
    assert_eq!(
        unrated.electrical_service(),
        ElectricalService::north_america_split_phase(),
        "a panel with no declared ampacity never fabricates one"
    );
    assert_eq!(unrated.electrical_service().main_breaker_a, None);
    assert_eq!(unrated.electrical_service().busbar_rating_a, None);
}

#[test]
fn multiple_hpxml_panels_warn_structured_and_leave_the_main_breaker_unset() {
    let dir = tempfile::tempdir().expect("temp dir");
    let panels = format!(
        "{}{}",
        panel_xml("PanelOne", 240, "100.0"),
        panel_xml("PanelTwo", 240, "125.0")
    );
    let config = hpxml_panel_config(dir.path(), &panels, None);
    let blueprint = DwellingBlueprint::from_config(config.clone()).expect("blueprint builds");
    let model = blueprint.validate().expect("blueprint validates");
    assert_eq!(
        model.electrical_service,
        ElectricalService::north_america_split_phase()
    );
    let warnings: Vec<&hares_types::Warning> = model
        .warnings
        .iter()
        .filter(|warning| {
            warning.source.as_ref() == "hpxml"
                && warning.message.contains("electric service panels")
        })
        .collect();
    assert_eq!(warnings.len(), 1, "one structured ambiguity warning");
    for needle in [
        "2 electric service panels",
        "PanelOne",
        "PanelTwo",
        "main_breaker_a",
    ] {
        assert!(
            warnings[0].message.contains(needle),
            "the warning names {needle}: {}",
            warnings[0].message
        );
    }
    let mut dwelling = blueprint.build().expect("dwelling builds");
    assert_eq!(
        dwelling.electrical_service(),
        ElectricalService::north_america_split_phase()
    );
    assert!(
        dwelling
            .take_warnings()
            .iter()
            .any(|warning| warning.message.contains("electric service panels")),
        "the ambiguity warning reaches the dwelling warning log"
    );
}

#[test]
fn explicit_config_service_overrides_hpxml_wholesale_without_merging() {
    let dir = tempfile::tempdir().expect("temp dir");
    let explicit = ElectricalService {
        main_breaker_a: Some(80),
        ..ElectricalService::iec_three_phase_400v()
    };
    let config = hpxml_panel_config(
        dir.path(),
        &panel_xml("ElectricPanel1", 240, "200.0"),
        Some(explicit),
    );
    let dwelling = Dwelling::from_config(config).expect("dwelling builds");

    assert_eq!(dwelling.electrical_service(), explicit);
    assert_eq!(dwelling.resolved_model().electrical_service, explicit);
    assert_eq!(dwelling.sim_config().grid.service, Some(explicit));
    assert_eq!(
        dwelling.electrical_service().main_breaker_a,
        Some(80),
        "the declared 200 A HPXML panel never merges into the explicit service"
    );
    assert_eq!(
        dwelling.electrical_service().phase,
        ServicePhase::ThreePhaseWye
    );
}

#[test]
fn upgrade_panel_preserves_busbar_rules_and_fails_closed_on_a_smaller_busbar() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = hpxml_panel_config(dir.path(), &panel_xml("ElectricPanel1", 240, "100.0"), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    dwelling
        .upgrade_panel(200, Some(225))
        .expect("an upgrade with a matching busbar applies");
    assert_eq!(dwelling.electrical_service().main_breaker_a, Some(200));
    assert_eq!(dwelling.electrical_service().busbar_rating_a, Some(225));
    assert_eq!(
        dwelling.resolved_model().electrical_service,
        dwelling.electrical_service()
    );

    dwelling
        .upgrade_panel(150, None)
        .expect("None leaves the existing busbar untouched");
    assert_eq!(dwelling.electrical_service().main_breaker_a, Some(150));
    assert_eq!(dwelling.electrical_service().busbar_rating_a, Some(225));

    let before = dwelling.electrical_service();
    let err = dwelling
        .upgrade_panel(300, None)
        .expect_err("a 300 A breaker on the 225 A busbar must fail closed");
    assert!(
        err.to_string().contains("busbar_rating_a"),
        "the error names the busbar rule: {err}"
    );
    assert_eq!(dwelling.electrical_service(), before);
    assert_eq!(dwelling.resolved_model().electrical_service, before);

    let err = dwelling
        .upgrade_panel(0, Some(200))
        .expect_err("a zero breaker rating must fail closed");
    assert!(err.to_string().contains("main_breaker_a"), "{err}");
    assert_eq!(dwelling.electrical_service(), before);
}

#[test]
fn upgrade_panel_none_busbar_fails_closed_when_existing_busbar_is_smaller() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("small-busbar.toml");
    write_grid_toml_with_service(
        &toml_path,
        60.0,
        1.0,
        Some(
            "{ line_to_neutral_v = 120.0, line_to_line_v = 240.0, standard = \"nec\", \
             busbar_rule = \"nec120_percent_opposite_ends\", main_breaker_a = 100, \
             busbar_rating_a = 150 }",
        ),
    );
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("dwelling builds");
    let before = dwelling.electrical_service();
    assert_eq!(before.main_breaker_a, Some(100));
    assert_eq!(before.busbar_rating_a, Some(150));

    let err = dwelling
        .upgrade_panel(200, None)
        .expect_err("200 A on the preserved 150 A busbar must fail closed");
    assert!(err.to_string().contains("busbar_rating_a"), "{err}");
    assert_eq!(dwelling.electrical_service(), before);
    assert_eq!(dwelling.resolved_model().electrical_service, before);

    dwelling
        .upgrade_panel(200, Some(200))
        .expect("raising the busbar explicitly succeeds");
    assert_eq!(dwelling.electrical_service().main_breaker_a, Some(200));
    assert_eq!(dwelling.electrical_service().busbar_rating_a, Some(200));
}

#[test]
fn invalid_set_electrical_service_leaves_live_state_untouched() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = hpxml_panel_config(dir.path(), &panel_xml("ElectricPanel1", 240, "100.0"), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    add_constant_load(&mut dwelling, 5_000.0);
    dwelling.step().expect("a step");
    let before_service = dwelling.electrical_service();
    let before_telem = dwelling.telemetry().expect("telemetry");
    let mut invalid = before_service;
    invalid.line_to_neutral_v = 0.0;
    let err = dwelling
        .set_electrical_service(invalid)
        .expect_err("an invalid service must fail closed");
    assert!(err.to_string().contains("line_to_neutral_v"), "{err}");
    assert_eq!(dwelling.electrical_service(), before_service);
    assert_eq!(dwelling.resolved_model().electrical_service, before_service);
    assert_eq!(dwelling.telemetry().expect("telemetry"), before_telem);
}

#[test]
fn valid_service_mutations_do_not_perturb_runtime_or_equipment_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = hpxml_panel_config(dir.path(), &panel_xml("ElectricPanel1", 240, "100.0"), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    add_constant_load(&mut dwelling, 5_000.0);
    for _ in 0..2 {
        dwelling.step().expect("step");
    }

    let before_service = dwelling.electrical_service();
    let before_model = dwelling.resolved_model().clone();
    let before_env = dwelling.latest_env().clone();
    let before_telem = dwelling.telemetry().expect("telemetry");
    let before_active_w = dwelling.electrical_solver.net_active_w();
    let before_reactive_var = dwelling.electrical_solver.net_reactive_var();
    let before_clock_step = dwelling.clock.current_step();
    let before_clock_time = dwelling.clock.current_time();
    let before_rng_pos = dwelling.rng.get_word_pos();
    let mut rng_snapshot = dwelling.rng.clone();
    let expected_next_draw = rng_snapshot.next_u64();
    let before_equipment_states: Vec<Vec<u8>> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();

    dwelling
        .upgrade_panel(200, Some(225))
        .expect("the upgrade applies");
    let after_service = dwelling.electrical_service();
    assert_ne!(after_service, before_service);

    let mut expected_model = before_model;
    expected_model.electrical_service = after_service;
    assert_eq!(
        dwelling.resolved_model(),
        &expected_model,
        "only the resolved model's electrical_service changes"
    );
    assert_eq!(dwelling.latest_env(), &before_env);
    assert_eq!(dwelling.electrical_solver.net_active_w(), before_active_w);
    assert_eq!(
        dwelling.electrical_solver.net_reactive_var(),
        before_reactive_var
    );
    assert_eq!(dwelling.clock.current_step(), before_clock_step);
    assert_eq!(dwelling.clock.current_time(), before_clock_time);
    assert_eq!(dwelling.rng.get_word_pos(), before_rng_pos);
    let mut rng_after_snapshot = dwelling.rng.clone();
    assert_eq!(rng_after_snapshot.next_u64(), expected_next_draw);
    let after_equipment_states: Vec<Vec<u8>> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();
    assert_eq!(
        after_equipment_states, before_equipment_states,
        "equipment dynamic state is unchanged"
    );

    let after_telem = dwelling.telemetry().expect("telemetry");
    let mut expected_telem = before_telem;
    expected_telem.panel_headroom_w = after_telem.panel_headroom_w;
    expected_telem.panel_headroom_va = after_telem.panel_headroom_va;
    assert_eq!(
        after_telem, expected_telem,
        "only the panel headroom telemetry changes"
    );
}
