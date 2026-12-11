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

use hares_core::Dwelling;
use hares_types::GridState;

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

fn fifty_hz_service() -> GridState {
    GridState {
        voltage_pu: 0.96,
        frequency_hz: 50.0,
        nominal_frequency_hz: 50.0,
        island_bus_voltage_pu: None,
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

/// A declared electrical service survives the build: the dwelling's
/// simulation config resolves the configured preset, so every consumer
/// (the equipment initialisation seam and service-aware sizing) reads the
/// service the input declared.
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
/// dwelling, matching the config-level resolution every consumer reads.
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
