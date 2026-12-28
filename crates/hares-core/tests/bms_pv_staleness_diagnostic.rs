//! The BMS stale-PV diagnostic still fires under the DEBUG guard.
//!
//! The diagnostic loop in the step pipeline is gated on
//! `tracing::enabled!(DEBUG)` so a build (or run) without DEBUG tracing
//! pays nothing for the actor walk and the two telemetry-key reads. The
//! gate must not change what the diagnostic emits when DEBUG tracing is
//! on: this run steps a real dwelling (the base-pv-battery sample, whose
//! PV produces while the BMS's previous-step PV view is still zero or
//! stale) under a DEBUG-level subscriber and asserts the event carries
//! the same fields with the threshold logic intact.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::span::Record;
use tracing::{Event, Id, Level, Metadata, Subscriber};

/// One captured event: the field name and formatted value pairs, in
/// emission order.
type CapturedFields = Vec<(&'static str, String)>;

/// A minimal capturing subscriber: it collects every DEBUG event's fields
/// and nothing else. `tracing-subscriber`'s `fmt` output would make the
/// assertions parse formatted prose; reading the event's fields directly
/// keeps the test on the emitted contract.
#[derive(Default)]
struct DebugEventCapture {
    events: std::sync::Mutex<Vec<CapturedFields>>,
}

struct FieldCollector {
    fields: CapturedFields,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields.push((field.name(), format!("{value:?}")));
    }
}

impl Subscriber for DebugEventCapture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= &Level::DEBUG
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> Id {
        // Spans are ignored: the diagnostic is a bare event.
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().level() != &Level::DEBUG {
            return;
        }
        let mut collector = FieldCollector { fields: Vec::new() };
        event.record(&mut collector);
        self.events
            .lock()
            .expect("capture mutex")
            .push(collector.fields);
    }

    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
    fn clone_span(&self, _span: &Id) -> Id {
        Id::from_u64(1)
    }

    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::DEBUG)
    }
}

fn field<'a>(captured: &'a CapturedFields, name: &str) -> &'a str {
    captured
        .iter()
        .find(|(key, _)| *key == name)
        .unwrap_or_else(|| panic!("the diagnostic event carries a '{name}' field"))
        .1
        .as_str()
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn pv_battery_dwelling() -> hares_core::Dwelling {
    let root = repo_root();
    let sim_config = hares_input::SimulationConfig::from_toml(
        // Midday start: the PV arrays produce from the first step, so the
        // BMS's previous-step PV view (zero on step 1) differs from the
        // actual generation by far more than the 5% threshold.
        "start_time = \"2023-06-01T12:00:00-07:00\"\nduration = 3600\ntime_res = 900\n",
    )
    .expect("the sim config parses");
    let config = hares_core::DwellingConfig {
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
        settings: hares_core::DwellingSettings::new(
            sim_config,
            // The battery's declared control: only a management mode (not
            // the Manual default) seeds the BMS actor the diagnostic reads.
            Some(json!({"Battery": {"bms_mode": json!({"SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 0.95,
                "solar_only_charging": false,
                "surplus_deadband_w": 0.0,
            }}).to_string()}})),
            1,
            None,
        ),
        zone_manifest: None,
    };
    hares_core::Dwelling::from_config(config).expect("the pv-battery dwelling assembles")
}

/// With a DEBUG-level subscriber attached, a dwelling step whose BMS sees
/// stale vs actual PV differing by more than 5% emits the staleness
/// diagnostic with its fields: the actor's name, both PV readings, the
/// difference, and the percentage above the threshold.
#[test]
fn the_staleness_diagnostic_fires_with_its_fields_under_debug_tracing() {
    let mut dwelling = pv_battery_dwelling();

    let capture = Arc::new(DebugEventCapture::default());
    tracing::subscriber::with_default(capture.clone(), || {
        for _ in 0..4 {
            dwelling.step().expect("the step succeeds");
        }
    });

    let staleness_events: Vec<CapturedFields> = capture
        .events
        .lock()
        .expect("capture mutex")
        .iter()
        .filter(|fields| {
            fields
                .iter()
                .any(|(key, value)| *key == "message" && value.contains("BMS PV staleness"))
        })
        .cloned()
        .collect();

    assert!(
        !staleness_events.is_empty(),
        "the first steps' zero-to-generation PV jump must trip the 5% \
         staleness diagnostic under a DEBUG subscriber"
    );

    let event = &staleness_events[0];
    // The actor name enters the event through its Debug spelling, so the
    // captured value carries the quotes.
    let actor = field(event, "actor").trim_matches('"');
    let stale: f64 = field(event, "bms_pv_stale_kw").parse().expect("stale kW");
    let actual: f64 = field(event, "bms_pv_actual_kw").parse().expect("actual kW");
    let diff: f64 = field(event, "diff_kw").parse().expect("diff kW");
    let pct: f64 = field(event, "pct").parse().expect("pct");

    assert!(
        actor.starts_with("BatteryManagementActor:"),
        "the diagnostic names the BMS actor, got {actor}"
    );
    assert!(
        (actual - stale).abs() > 0.05 * stale.max(actual).max(0.01),
        "the diagnostic only fires past the 5% threshold, got stale {stale} actual {actual}"
    );
    assert!(
        (diff - (actual - stale).abs()).abs() < 1e-9,
        "diff_kw is the absolute stale-actual difference"
    );
    let max_pv = stale.max(actual).max(0.01);
    assert!(
        (pct - diff / max_pv * 100.0).abs() < 1e-9,
        "pct is the difference against the larger PV reading"
    );
    assert!(pct > 5.0, "the emitted event crossed the 5% threshold");
}
