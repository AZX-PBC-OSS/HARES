//! HPXML load-fraction assembly: a dwelling built from an HPXML document
//! whose systems declare a partial `FractionHeatLoadServed` /
//! `FractionCoolLoadServed` runs those systems at the declared fraction,
//! and a document whose fraction is outside the HPXML domain fails the
//! build before any simulation starts.
//!
//! The fraction travels the real path: `hvac_values` parses it into the
//! system, `resolve_hvac` writes it into the typed payload, and
//! `Dwelling::from_config` merges and initializes the equipment. The
//! assertions read the equipment's own published flows after a step, not
//! an internal config field.
//!
//! The cooling and heat-pump heating classes enforce First-Law conservation
//! at the service boundary: the served thermal and moisture delivery scales
//! with the fraction exactly as the metered electric input does, so the
//! delivered output per metered watt is not inflated by `1 / sf`. The
//! end-to-end tests below drive the assembled dwellings through the
//! production step pipeline, which validates every successful HVAC step with
//! `verify_equipment_thermal_consistency`.
//!
//! The same module owns the transient control-signal `LoadFraction`: a Step 2
//! actor or a pre-step `Dwelling::apply_control` scales the equipment for one
//! step and the next step returns to full load, compared against an
//! uncontrolled twin and an explicitly released reference.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, TimeZone};
use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::actor::Actor;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::{ControlSignal, CoreOutput, EnvironmentState, HaresError, TelemetryField};

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

fn config(
    hpxml: &Path,
    month: u32,
    day: u32,
    hour: u32,
    duration_hours: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, month, day, hour, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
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
                duration: Duration::hours(duration_hours),
                time_res: Duration::seconds(3600),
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
            },
            overrides,
            1,
            None,
        ),
    }
}

/// The heating fraction of `base.xml` replaced with `value`, written to a
/// fresh temporary home. The anchor is the one `FractionHeatLoadServed`
/// element the fixture carries.
fn home_with_heating_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    assert_eq!(
        base.matches("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>")
            .count(),
        1,
        "the heating-fraction anchor must be unique in the fixture"
    );
    let edited = base.replacen(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The cooling fraction of the ResStock sample home replaced with `value`,
/// written to a fresh temporary home. The anchor is the single
/// `FractionCoolLoadServed` element the fixture carries (shipped at 0.4, the
/// partial fraction the same home runs at in the golden fleet).
fn resstock_home_with_cooling_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let source = project_root().join("tests/fixtures/resstock/2025.1/bldg0000002/home.xml");
    let base = std::fs::read_to_string(&source).expect("the ResStock home reads");
    assert_eq!(
        base.matches("<FractionCoolLoadServed>0.4</FractionCoolLoadServed>")
            .count(),
        1,
        "the cooling-fraction anchor must be unique in the ResStock home"
    );
    let edited = base.replacen(
        "<FractionCoolLoadServed>0.4</FractionCoolLoadServed>",
        &format!("<FractionCoolLoadServed>{value}</FractionCoolLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The published flows of the dwelling's equipment named `name`.
fn core_output<'a>(dwelling: &'a Dwelling, name: &str) -> &'a CoreOutput {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .core_output()
}

fn thermal_output_w(dwelling: &Dwelling, name: &str) -> f64 {
    core_output(dwelling, name)
        .flows
        .thermal_output_w
        .unwrap_or_else(|| panic!("'{name}' publishes thermal output"))
}

fn electric_w(dwelling: &Dwelling, name: &str) -> f64 {
    core_output(dwelling, name)
        .flows
        .electric_w
        .unwrap_or_else(|| panic!("'{name}' publishes electric power"))
        .net_consumption_w()
}

/// A deterministic Step 2 actor that dispatches a transient `LoadFraction`
/// to `ASHP Heater` on exactly one step, through the same
/// `ControlSignal`/`DispatchRequest` boundary a demand-response actor uses.
struct EmitLoadFractionActor {
    name: String,
    step: u64,
    idx: u64,
    fraction: f64,
}

impl EmitLoadFractionActor {
    fn new(name: &str, step: u64, fraction: f64) -> Self {
        Self {
            name: name.to_string(),
            step,
            idx: 0,
            fraction,
        }
    }
}

impl Actor for EmitLoadFractionActor {
    fn name(&self) -> &str {
        &self.name
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        if self.idx == self.step {
            out.push(DispatchRequest {
                target: DispatchTarget::ByName(Arc::from("ASHP Heater")),
                signal: ControlSignal::LoadFraction {
                    fraction: self.fraction,
                },
                priority: PriorityTier::UserOverride,
            });
        }
        self.idx += 1;
    }
}

/// Assert that `partial` is `fraction` of `full` on an extensive served
/// surface, both read from the same step of two dwellings that started from
/// the same state. `full` must be non-zero so a surface that never ran fails
/// loudly instead of passing vacuously.
fn assert_scales_by(partial: f64, full: f64, fraction: f64, surface: &str) {
    assert!(
        full.abs() > 0.0,
        "the full-fraction run must exercise '{surface}' so the ratio is meaningful"
    );
    let ratio = partial / full;
    assert!(
        (ratio - fraction).abs() < 1e-9,
        "the {fraction} load fraction must scale '{surface}': \
         full={full}, partial={partial}, ratio={ratio}"
    );
}

/// Assert the intensive COP is invariant between the two runs and the
/// delivered output per metered watt is invariant and no larger than the coil
/// COP, so the delivered efficiency is not inflated by `1 / sf`. Each
/// `delivered_cop` is the served output per metered watt as a positive
/// magnitude (heating output over input, cooling magnitude over input).
fn assert_cop_invariant(
    full_cop: f64,
    partial_cop: f64,
    full_delivered_cop: f64,
    partial_delivered_cop: f64,
    surface: &str,
) {
    assert!(
        (full_cop - partial_cop).abs() < 1e-9,
        "the intensive COP must stay invariant under space_fraction for '{surface}': \
         full={full_cop}, partial={partial_cop}"
    );
    assert!(
        (full_delivered_cop - partial_delivered_cop).abs() < 1e-9,
        "the delivered {surface} per metered watt must not be inflated by 1 / sf: \
         full={full_delivered_cop}, partial={partial_delivered_cop}"
    );
    assert!(
        partial_delivered_cop < full_cop,
        "the delivered {surface} after duct loss cannot exceed the coil COP: \
         delivered={partial_delivered_cop}, cop={full_cop}"
    );
}

/// A January step built from a partial `FractionHeatLoadServed` delivers
/// the fraction of the heating the same step delivers at 1.0: the HPXML
/// fraction reaches the assembled furnace's runtime scaling. The two
/// dwellings start from the same state, so the delivered output ratio is
/// the fraction.
#[test]
fn partial_hpxml_heating_fraction_scales_the_assembled_heater() {
    let (_full_dir, full_path) = home_with_heating_fraction("1.0");
    let (_partial_dir, partial_path) = home_with_heating_fraction("0.4");

    let mut full = Dwelling::from_config(config(&full_path, 1, 15, 10, 1, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 1, 15, 10, 1, None))
        .expect("the partial-fraction dwelling builds");
    full.step().expect("the full-fraction dwelling steps");
    partial.step().expect("the partial-fraction dwelling steps");

    let full_thermal = thermal_output_w(&full, "Gas Furnace");
    let partial_thermal = thermal_output_w(&partial, "Gas Furnace");
    assert!(
        full_thermal > 0.0,
        "the full-fraction furnace must deliver heat in the January window"
    );
    let ratio = partial_thermal / full_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 HPXML heating fraction must scale the assembled furnace's output: \
         full={full_thermal}, partial={partial_thermal}, ratio={ratio}"
    );
    let electric_ratio = electric_w(&partial, "Gas Furnace") / electric_w(&full, "Gas Furnace");
    assert!(
        (electric_ratio - 0.4).abs() < 1e-6,
        "the HPXML fraction must scale the assembled furnace's metered input too: ratio={electric_ratio}"
    );
}

/// A `fraction_load_served` override supplied through the dwelling's
/// override channel reaches the assembled furnace: the run draws the
/// fraction of the input the same run draws with no override. This is the
/// override end of the same path the HPXML document drives.
#[test]
fn fraction_load_served_override_scales_the_assembled_heater() {
    let mut baseline = Dwelling::from_config(config(&fixture("base.xml"), 1, 15, 10, 1, None))
        .expect("the baseline dwelling builds");
    let mut overridden = Dwelling::from_config(config(
        &fixture("base.xml"),
        1,
        15,
        10,
        1,
        Some(serde_json::json!({"Gas Furnace": {"fraction_load_served": 0.4}})),
    ))
    .expect("the overridden dwelling builds");
    baseline.step().expect("the baseline dwelling steps");
    overridden.step().expect("the overridden dwelling steps");

    let baseline_thermal = thermal_output_w(&baseline, "Gas Furnace");
    let overridden_thermal = thermal_output_w(&overridden, "Gas Furnace");
    assert!(
        baseline_thermal > 0.0,
        "the baseline furnace must deliver heat in the January window"
    );
    let ratio = overridden_thermal / baseline_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 fraction_load_served override must scale the assembled furnace's output: \
         baseline={baseline_thermal}, overridden={overridden_thermal}, ratio={ratio}"
    );
}

/// A partial `FractionCoolLoadServed` Room AC assembled from the real
/// ResStock home conserves the First Law at its first cooling step: the
/// served sensible cooling, served latent (moisture) cooling, delivered
/// thermal output, and metered electricity all scale by the same fraction
/// the step delivers at 1.0. The two dwellings start from the same state,
/// so the control resolves the same gross coil output and the ratio isolates
/// the fraction.
///
/// The step runs through the production pipeline, which validates each
/// successful HVAC step with `verify_equipment_thermal_consistency`: a
/// served thermal port that disagreed with the equipment's own
/// `CoreOutput.flows.thermal_output_w` would fail the step. The intensive
/// COP stays invariant and the delivered cooling per metered watt is not
/// inflated by `1 / sf` (it stays at or below the coil COP).
#[test]
fn partial_fraction_room_ac_conserves_served_cooling_and_moisture() {
    let (_full_dir, full_path) = resstock_home_with_cooling_fraction("1.0");
    let (_partial_dir, partial_path) = resstock_home_with_cooling_fraction("0.4");

    let mut full = Dwelling::from_config(config(&full_path, 7, 20, 0, 24, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 7, 20, 0, 24, None))
        .expect("the partial-fraction dwelling builds");

    for _ in 0..24 {
        full.step().expect("the full-fraction dwelling steps");
        partial.step().expect("the partial-fraction dwelling steps");
        let full_electric = electric_w(&full, "Room AC");
        if full_electric == 0.0 {
            continue;
        }

        let full_flows = core_output(&full, "Room AC");
        let partial_flows = core_output(&partial, "Room AC");
        let full_thermal = full_flows
            .flows
            .thermal_output_w
            .expect("the Room AC publishes thermal output");
        let full_sensible = full_flows
            .flows
            .sensible_cooling_w
            .expect("the Room AC publishes sensible cooling");
        let full_latent = full_flows
            .flows
            .latent_cooling_w
            .expect("the Room AC publishes latent cooling");
        assert!(
            full_thermal < 0.0 && full_latent < 0.0,
            "the full-fraction Room AC must deliver cooling and condense moisture at its first \
             cooling step: thermal={full_thermal}, latent={full_latent}"
        );

        assert_scales_by(
            partial_flows.flows.thermal_output_w.unwrap(),
            full_thermal,
            0.4,
            "delivered thermal output",
        );
        assert_scales_by(
            partial_flows.flows.sensible_cooling_w.unwrap(),
            full_sensible,
            0.4,
            "served sensible cooling",
        );
        assert_scales_by(
            partial_flows.flows.latent_cooling_w.unwrap(),
            full_latent,
            0.4,
            "served latent cooling",
        );
        assert_scales_by(
            electric_w(&partial, "Room AC"),
            full_electric,
            0.4,
            "metered electricity",
        );

        let full_cop = full_flows
            .performance
            .cop
            .expect("the Room AC publishes a COP while cooling");
        let partial_cop = partial_flows
            .performance
            .cop
            .expect("the partial Room AC publishes a COP while cooling");
        assert_cop_invariant(
            full_cop,
            partial_cop,
            -full_thermal / full_electric,
            -partial_flows.flows.thermal_output_w.unwrap() / electric_w(&partial, "Room AC"),
            "cooling",
        );
        return;
    }
    panic!("the full-fraction Room AC must draw power over the July day");
}

/// A partial `FractionHeatLoadServed` air-source heat pump assembled from the
/// multi-system HPXML document conserves the First Law at its first heating
/// step: the served heat and the metered electricity both scale by the same
/// fraction the step delivers at 1.0, the intensive COP stays invariant, and
/// the delivered heat per metered watt is not inflated by `1 / sf`.
///
/// The fixture declares every heat pump at `FractionHeatLoadServed = 0.1`; the
/// full-fraction reference raises only the air-source heater to 1.0 through
/// the dwelling override channel. Both dwellings start from the same state,
/// so the control resolves the same gross heat-pump output and the ratio
/// isolates the fraction. The step runs through the production pipeline, so
/// `verify_equipment_thermal_consistency` validates the served thermal port
/// against the equipment's own `CoreOutput`.
#[test]
fn partial_fraction_heat_pump_heating_conserves_served_heat() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut partial = Dwelling::from_config(config(&hpxml, 1, 15, 10, 1, None))
        .expect("the partial-fraction dwelling builds");
    let mut full = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        1,
        Some(serde_json::json!({"ASHP Heater": {"fraction_heating_load_served": 1.0}})),
    ))
    .expect("the full-fraction dwelling builds");
    partial.step().expect("the partial-fraction dwelling steps");
    full.step().expect("the full-fraction dwelling steps");

    let full_flows = core_output(&full, "ASHP Heater");
    let partial_flows = core_output(&partial, "ASHP Heater");
    let full_thermal = full_flows
        .flows
        .thermal_output_w
        .expect("the ASHP heater publishes thermal output");
    assert!(
        full_thermal > 0.0,
        "the full-fraction ASHP heater must deliver heat in the January window"
    );

    assert_scales_by(
        partial_flows.flows.thermal_output_w.unwrap(),
        full_thermal,
        0.1,
        "delivered thermal output",
    );
    let full_electric = electric_w(&full, "ASHP Heater");
    assert_scales_by(
        electric_w(&partial, "ASHP Heater"),
        full_electric,
        0.1,
        "metered electricity",
    );

    let full_cop = full_flows
        .performance
        .cop
        .expect("the ASHP heater publishes a COP while heating");
    let partial_cop = partial_flows
        .performance
        .cop
        .expect("the partial ASHP heater publishes a COP while heating");
    assert_cop_invariant(
        full_cop,
        partial_cop,
        full_thermal / full_electric,
        partial_flows.flows.thermal_output_w.unwrap() / electric_w(&partial, "ASHP Heater"),
        "heat",
    );
}

/// The multi-system HPXML document with the air-source heater raised to serve
/// the full heating load and its backup element disabled, so a transient
/// `LoadFraction` scales the served heat and the metered electricity exactly.
fn compressor_only_ashp_overrides() -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "ASHP Heater": {
            "fraction_heating_load_served": 1.0,
            "backup_capacity_w": 0.0,
        }
    }))
}

/// A Step 2 actor's transient `LoadFraction` reaches the assembled air-source
/// heat pump on the step it is dispatched, and the next step automatically
/// returns to full load without a second signal.
///
/// `LoadFraction` scales the compressor and fan, so the ASHP's backup element
/// is disabled to make the served heat and the metered electricity scale
/// exactly. The controlled dwelling and its twin start from the same state, so
/// the first-step output ratio is the dispatched fraction. At the second step
/// the controlled dwelling receives no new signal: its output matches a
/// reference dwelling that was explicitly released to full load on the same
/// step, proving the transient reset rather than a sticky signal. Both the
/// controlled and reference dwellings carry the first step's curtailed state,
/// so the comparison is not confounded by the colder zone the first step left.
/// The January start hour is chosen so the recovery step still carries a
/// heating load: an exact-Schur slab delivers more of the internal radiant
/// gain directly to the zone air, and a later hour leaves the zone satisfied
/// with a zero recovery load, which would make the comparison vacuous.
#[test]
fn actor_load_fraction_scales_the_assembled_heat_pump_and_recovers_next_step() {
    let hpxml = fixture("base-hvac-multiple.xml");

    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        9,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut released = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        9,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the released dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        9,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.5,
        )))
        .expect("the curtailing actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.5,
        )))
        .expect("the reference actor registers");
    // The reference is explicitly released to full load on step 1, the
    // automatic reset the controlled dwelling must reproduce without a signal.
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_release",
            1,
            1.0,
        )))
        .expect("the release actor registers");

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let twin_thermal = thermal_output_w(&twin, "ASHP Heater");
    let twin_electric = electric_w(&twin, "ASHP Heater");
    assert!(
        twin_thermal > 0.0 && twin_electric > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_scales_by(
        thermal_output_w(&controlled, "ASHP Heater"),
        twin_thermal,
        0.5,
        "heat-pump thermal output",
    );
    assert_scales_by(
        electric_w(&controlled, "ASHP Heater"),
        twin_electric,
        0.5,
        "heat-pump metered electricity",
    );

    controlled
        .step()
        .expect("the controlled dwelling steps without a second signal");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let controlled_thermal = thermal_output_w(&controlled, "ASHP Heater");
    let released_thermal = thermal_output_w(&released, "ASHP Heater");
    assert!(
        released_thermal > 0.0,
        "the explicitly released reference heat pump must run on the recovery step"
    );
    assert!(
        (controlled_thermal - released_thermal).abs() <= 1e-9_f64.max(released_thermal * 1e-9),
        "the next step must recover to full load without a second signal: \
         controlled={controlled_thermal}, explicitly released={released_thermal}"
    );
    let controlled_electric = electric_w(&controlled, "ASHP Heater");
    let released_electric = electric_w(&released, "ASHP Heater");
    assert!(
        (controlled_electric - released_electric).abs() <= 1e-9_f64.max(released_electric * 1e-9),
        "the next step's metered electricity must recover without a second signal: \
         controlled={controlled_electric}, explicitly released={released_electric}"
    );
}

/// A `LoadFraction(0.0)` dispatched by a Step 2 actor holds the assembled heat
/// pump off for that step and the next step runs again without a second signal:
/// the zero fraction is transient, not a latch.
#[test]
fn actor_zero_load_fraction_holds_the_heat_pump_off_for_one_step() {
    let hpxml = fixture("base-hvac-multiple.xml");

    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut released = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the released dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.0,
        )))
        .expect("the curtailing actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.0,
        )))
        .expect("the reference actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_release",
            1,
            1.0,
        )))
        .expect("the release actor registers");

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");
    assert!(
        thermal_output_w(&twin, "ASHP Heater") > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_eq!(
        thermal_output_w(&controlled, "ASHP Heater"),
        0.0,
        "a zero load fraction must hold the compressor-only heat pump off"
    );
    assert_eq!(
        electric_w(&controlled, "ASHP Heater"),
        0.0,
        "a zero load fraction must hold the compressor-only heat pump's draw off"
    );

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    let controlled_thermal = thermal_output_w(&controlled, "ASHP Heater");
    let released_thermal = thermal_output_w(&released, "ASHP Heater");
    assert!(
        controlled_thermal > 0.0,
        "the next step must run the heat pump again without a second signal"
    );
    assert!(
        (controlled_thermal - released_thermal).abs() <= 1e-9_f64.max(released_thermal * 1e-9),
        "the next step must recover to full load without a second signal: \
         controlled={controlled_thermal}, explicitly released={released_thermal}"
    );
}

/// A `LoadFraction` queued on the dwelling before the step (the external-input
/// channel, not an actor) reaches the assembled heat pump the same way.
#[test]
fn pre_step_load_fraction_scales_the_assembled_heat_pump() {
    let hpxml = fixture("base-hvac-multiple.xml");

    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        1,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        1,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled.apply_control("ASHP Heater", ControlSignal::LoadFraction { fraction: 0.5 });

    controlled.step().expect("the controlled dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let twin_thermal = thermal_output_w(&twin, "ASHP Heater");
    assert!(
        twin_thermal > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_scales_by(
        thermal_output_w(&controlled, "ASHP Heater"),
        twin_thermal,
        0.5,
        "pre-step heat-pump thermal output",
    );
}

/// An HPXML heating fraction outside `[0.0, 1.0]` (or non-finite) fails the
/// dwelling build, naming the element and the system, before any step runs.
#[test]
fn out_of_range_hpxml_heating_fraction_fails_the_build() {
    for bad in ["1.5", "-0.1", "NaN", "inf"] {
        let (_dir, path) = home_with_heating_fraction(bad);
        let err = Dwelling::from_config(config(&path, 1, 15, 10, 1, None))
            .err()
            .unwrap_or_else(|| panic!("the fraction {bad} must fail the build"));
        assert!(
            matches!(err, HaresError::Io(_)),
            "the fraction {bad} must fail at the HPXML parse boundary, got {err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("FractionHeatLoadServed") && message.contains("HeatingSystem1"),
            "the rejection must name the element and the system: {message}"
        );
    }
}
