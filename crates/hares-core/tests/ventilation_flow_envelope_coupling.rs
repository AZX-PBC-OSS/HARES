//! The envelope's mechanical-ventilation flow is the equipment's own
//! per-step flow, not a rated constant: `HoursInOperation` scales the fan
//! energy, the reported flow and the envelope's ventilation load
//! together, and the `balanced` field's resolved value is the one
//! derivation the envelope's recovery gate reads.

use arrow::array::Float64Array;
use arrow::record_batch::RecordBatch;
use hares_core::dwelling::DwellingBlueprintBuilder;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, RunResult};
use hares_input::{
    DefaultsSource, EquipmentSpec, InputSource, SimulationConfig, WeatherFormat, WeatherInput,
};
use hares_types::{EndUse, FuelType, telemetry_keys as tk};
use std::path::PathBuf;
use std::sync::Arc;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_toml() -> String {
    // One winter day at 900 s: the fixture's January weather keeps the
    // indoor-outdoor difference far from zero, so the forced-ventilation
    // load is readable.
    r#"
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 900
output_chunk_size = 128

[[reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"
"#
    .to_string()
}

/// The fixture dwelling's build configuration with the weather given: the
/// bypass scenarios run it on synthetic constant-condition weather years.
fn dwelling_config_with_weather(weather: WeatherInput) -> DwellingConfig {
    let fixture = project_root().join(HPXML_FIXTURE);
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather,
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&sim_toml()).expect("sim config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

/// The typed HRV payload the assembly scenarios vary: the given
/// `hours_in_operation` and `balanced` fields over the shared ratings.
fn hrv_payload(hours_in_operation: Option<f64>, balanced: Option<bool>) -> serde_json::Value {
    let mut data = serde_json::json!({
        "flow_rate_m3_s": 0.035,
        "fan_power_w": 50.0,
        "ventilation_type": "hrv",
        "sensible_effectiveness": 0.70,
        "latent_effectiveness": 0.0
    });
    if let Some(hours) = hours_in_operation {
        data["hours_in_operation"] = serde_json::json!(hours);
    }
    if let Some(balanced) = balanced {
        data["balanced"] = serde_json::json!(balanced);
    }
    data
}

/// The ventilation end use's spec: a typed Ventilation payload the
/// dwelling-level override layer lands on. The typed config serialized to
/// its parameters is the form the HPXML resolver's own specs carry: the
/// schedule-source power resolution reads the parameters map.
fn fan_spec(ventilation: serde_json::Value) -> EquipmentSpec {
    let typed = hares_equipment::EquipmentConfig::with_payload(
        "Ventilation Fan".to_string(),
        "Ventilation Fan".to_string(),
        hares_equipment::ConfigPayload::Typed {
            type_name: "Ventilation".to_string(),
            version: 1,
            data: ventilation.clone(),
        },
    );
    EquipmentSpec {
        distribution_system_idref: None,
        name: "Ventilation Fan".to_string(),
        instance_name: None,
        fuel_type: FuelType::Electric,
        parameters: ventilation.as_object().cloned().unwrap_or_default(),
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

/// A dwelling whose ventilation fan is the typed Ventilation payload
/// `ventilation` carries, with `overrides` as the dwelling-level override
/// layer above it, run on `weather`. Every other input is the fixture's
/// own, assembled through the production blueprint builder.
fn fan_override_dwelling(
    ventilation: serde_json::Value,
    overrides: Option<serde_json::Value>,
    weather: WeatherInput,
) -> Dwelling {
    let mut config = dwelling_config_with_weather(weather);
    config.settings.overrides = overrides;
    let mut builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builds");
    builder.remove_equipment_by_end_use(&[EndUse::VENTILATION]);
    builder
        .add_equipment_spec(fan_spec(ventilation))
        .expect("the ventilation spec joins the assembly");
    builder
        .freeze()
        .and_then(|blueprint| blueprint.build())
        .expect("dwelling builds")
}

/// A dwelling whose ventilation fan is a typed HRV with the given
/// `hours_in_operation` and `balanced` fields; every other input is the
/// fixture's own.
fn built_dwelling(hours_in_operation: Option<f64>, balanced: Option<bool>) -> Dwelling {
    fan_override_dwelling(
        hrv_payload(hours_in_operation, balanced),
        None,
        WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
    )
}

/// One frame column's values across a finished run's memory report.
fn frame_column(run: &RunResult, column_name: &str) -> Vec<f64> {
    let batches: Vec<RecordBatch> = run.reports[0].batches().to_vec();
    assert!(!batches.is_empty(), "the memory report retains batches");
    let mut out = Vec::new();
    for batch in &batches {
        let column = batch.column_by_name(column_name).unwrap_or_else(|| {
            panic!(
                "the report carries the {column_name} column: {:?}",
                batch
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| f.name())
                    .collect::<Vec<_>>()
            )
        });
        let column = column
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("the {column_name} column is f64"));
        out.extend(column.iter().flatten());
    }
    out
}

/// The run's per-step envelope forced-ventilation heat gain (W) for the
/// indoor zone, from the memory report's frames.
fn forced_ventilation_series(hours: Option<f64>, balanced: Option<bool>) -> Vec<f64> {
    let mut dwelling = built_dwelling(hours, balanced);
    let _catalogue = dwelling.catalogue();
    let result = dwelling.simulate().expect("run completes");
    frame_column(&result, "Forced Ventilation Heat Gain - Indoor (W)")
}

/// A unit running 12 of 24 hours loads the envelope at half the
/// full-schedule rate: the equipment's schedule fraction scales the
/// envelope's forced flow as it scales the fan power, so the 12-hour
/// run's ventilation load integral halves against the otherwise
/// identical `None` run. The band's width is the runs' own feedback: the
/// two zone-temperature trajectories differ because the loads differ,
/// so the ratio concentrates near 0.5 without being pinned to it.
#[test]
fn hours_in_operation_scales_the_envelope_ventilation_load() {
    let full = forced_ventilation_series(None, None);
    let half = forced_ventilation_series(Some(12.0), None);

    let energy_full: f64 = full.iter().map(|v| v.abs()).sum();
    let energy_half: f64 = half.iter().map(|v| v.abs()).sum();
    assert!(
        energy_full > 0.0,
        "the full-schedule run must carry a nonzero forced-ventilation load, got {energy_full}"
    );
    let ratio = energy_half / energy_full;
    assert!(
        (0.3..=0.7).contains(&ratio),
        "the 12-hour schedule must halve the envelope's ventilation load \
         (the fan power already halves), got ratio {ratio}"
    );
}

/// A typed HRV with the `balanced` field unset behaves exactly as the
/// same config with the field set to the type's own derivation (an HRV
/// is balanced): the two runs agree on bits. The unset field resolves
/// from `ventilation_type`, so nothing reads the raw `None` as
/// unbalanced.
#[test]
fn the_unset_balanced_field_agrees_with_the_type_derivation() {
    let unset = forced_ventilation_series(None, None);
    let explicit = forced_ventilation_series(None, Some(true));
    assert_eq!(
        unset.len(),
        explicit.len(),
        "the two runs record the same number of steps"
    );
    for (step, (a, b)) in unset.iter().zip(explicit.iter()).enumerate() {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "step {step}: the unset balanced field must resolve to the HRV's \
             own balance, so the runs agree on bits: {a} vs {b}"
        );
    }
}

/// The prepared duct context carries the ventilation configuration's own
/// mechanical supply/exhaust direction and flow split. A balanced type fills
/// both sides, an exhaust-only type fills only the exhaust, a supply-only
/// type fills only the supply, and an explicit unbalanced declaration with no
/// type falls back to `Unknown` with no directional flow.
#[test]
fn prepared_duct_context_carries_the_configured_mechanical_direction() {
    use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

    let payload = |ventilation_type: Option<&str>, balanced: Option<bool>| {
        let mut data = serde_json::json!({
            "flow_rate_m3_s": 0.035,
            "fan_power_w": 50.0
        });
        if let Some(value) = ventilation_type {
            data["ventilation_type"] = serde_json::json!(value);
        }
        if let Some(value) = balanced {
            data["balanced"] = serde_json::json!(value);
        }
        data
    };
    let weather = fixture_weather(FIXTURE_WINTER_EPW);
    let cases = [
        (
            "hrv",
            payload(Some("hrv"), None),
            Direction::Balanced,
            0.035,
            0.035,
        ),
        (
            "erv",
            payload(Some("erv"), None),
            Direction::Balanced,
            0.035,
            0.035,
        ),
        (
            "exhaust only",
            payload(Some("exhaust only"), None),
            Direction::Exhaust,
            0.0,
            0.035,
        ),
        (
            "supply only",
            payload(Some("supply only"), None),
            Direction::Supply,
            0.035,
            0.0,
        ),
        (
            "explicit unbalanced without type",
            payload(None, Some(false)),
            Direction::Unknown,
            0.0,
            0.0,
        ),
    ];
    for (label, ventilation, expected_direction, expected_supply, expected_exhaust) in cases {
        let mut dwelling = fan_override_dwelling(ventilation, None, weather.clone());
        dwelling.step().expect("the fixture step succeeds");
        let context = dwelling.thermal_solver().last_prepared_duct_step_context();
        assert_eq!(
            context.mechanical_direction, expected_direction,
            "{label}: the prepared context carries the configuration's direction"
        );
        assert!(
            (context.mechanical_supply_m3_s - expected_supply).abs() < 1e-12,
            "{label}: supply flow {} must equal {expected_supply}",
            context.mechanical_supply_m3_s
        );
        assert!(
            (context.mechanical_exhaust_m3_s - expected_exhaust).abs() < 1e-12,
            "{label}: exhaust flow {} must equal {expected_exhaust}",
            context.mechanical_exhaust_m3_s
        );
    }
}

/// An HPXML dwelling has no scheduled-combination declaration, so its
/// unbalanced fan keeps the quadrature airflow combination through the real
/// document and equipment assembly path.
#[test]
fn hpxml_unbalanced_ventilation_defaults_to_quadrature_combination() {
    let mut dwelling = hpxml_dwelling(
        &ventilation_fan_block("exhaust only", ""),
        fixture_weather(FIXTURE_WINTER_EPW),
        WINTER_MONTH,
        WINTER_START_DAY,
        1,
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .scheduled_combination,
        hares_envelope::ScheduledVentilationCombination::Quadrature
    );

    dwelling.step().expect("the unbalanced fan step succeeds");
    let gains = dwelling.thermal_solver().component_gains();
    assert!(gains.forced_vent_m3_s > 0.0);
    let natural = gains.raw_infiltration_m3_s + gains.natural_vent_m3_s;
    let expected = (natural * natural + gains.forced_vent_m3_s * gains.forced_vent_m3_s).sqrt();
    assert!(
        (gains.total_airflow_m3_s - expected).abs() < 1e-12,
        "HPXML must retain quadrature flow {expected} m3/s, got {} m3/s",
        gains.total_airflow_m3_s
    );
}

/// A fan stopped by control for this step contributes no mechanical flow to
/// this step's prepared duct context. The context must not retain the prior
/// running step's effective flow until after ideal-capacity evaluation.
#[test]
fn prepared_duct_context_tracks_fan_control_on_the_same_step() {
    let mut dwelling = built_dwelling(None, None);
    dwelling.step().expect("the running fan step succeeds");
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_duct_step_context()
            .mechanical_supply_m3_s,
        0.035
    );

    dwelling.apply_control(
        "Ventilation Fan",
        hares_types::ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        },
    );
    dwelling.step().expect("the controlled-off step succeeds");
    let committed_fan_flow = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Ventilation Fan")
        .and_then(|equipment| equipment.effective_ventilation_flow_m3_s());
    assert_eq!(committed_fan_flow, Some(0.0));
    let context = dwelling.thermal_solver().last_prepared_duct_step_context();
    assert_eq!(context.mechanical_supply_m3_s, 0.0);
    assert_eq!(context.mechanical_exhaust_m3_s, 0.0);
}

// ===========================================================================
// HPXML end to end: ERV latent recovery and the Balanced fan
// ===========================================================================
//
// The typed-config tests above prove the envelope's flow coupling in
// isolation; the tests below drive real HPXML documents through
// `Dwelling::from_config`, the composition production runs: the HPXML
// resolver derives the core effectiveness from the declared HVI/CSA C439
// recovery ratings, the equipment applies it per step, and the dwelling
// propagates it to the thermal solver whose ventilation load and humidity
// balance consume it.

/// The HVI/CSA C439 rating condition's airflow and fan power, so every
/// fan's rated metrics are declared at the condition the derivation
/// inverts them at.
const RATED_FLOW_CFM: f64 = 110.0;
const RATED_FAN_POWER_W: f64 = 60.0;

/// The parity fixture the HPXML runs build on: a gas furnace and a
/// central air conditioner whose latent load the ventilation recovery
/// feeds.
const HPXML_FIXTURE: &str = "tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh";

/// A checked-in humid-climate weather year: outdoor air wetter than the
/// air-conditioned zone holds, the regime an ERV's latent recovery exists for.
const HUMID_SUMMER_EPW: &str = "tests/fixtures/resstock/2024.2/weather/G1200310.epw";

/// The shared Denver weather year: deep winter for the frost-derating and
/// balanced-fan runs.
const FIXTURE_WINTER_EPW: &str = "data/examples/USA_CO_Denver.epw";

/// The humid summer window: late July, days of sustained high dew
/// points.
const SUMMER_MONTH: u32 = 7;
const SUMMER_START_DAY: u32 = 20;
const SUMMER_DAYS: i64 = 4;

/// Deep winter: outdoor air far below the defrost threshold, so an
/// HRV/ERV core frost-derates and the recovery's saving is measurable
/// against the zone's heat balance.
const WINTER_MONTH: u32 = 1;
const WINTER_START_DAY: u32 = 1;
const WINTER_DAYS: i64 = 2;

/// A whole-building `<VentilationFan>` block: `fan_type` with the
/// recovery ratings `recovery_ratings` declares, at the shared rating
/// flow and power.
fn ventilation_fan_block(fan_type: &str, recovery_ratings: &str) -> String {
    format!(
        "<MechanicalVentilation><VentilationFans>\
         <VentilationFan>\
         <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
         <FanType>{fan_type}</FanType>\
         <RatedFlowRate>{RATED_FLOW_CFM}</RatedFlowRate>\
         <FanPower>{RATED_FAN_POWER_W}</FanPower>\
         {recovery_ratings}\
         </VentilationFan>\
         </VentilationFans></MechanicalVentilation>"
    )
}

/// The HRV's adjusted sensible rating: the same number the ASRE/ATRE ERV
/// below declares, so the two runs' derived sensible effectiveness is the
/// same value and the comparison isolates the latent axis.
const ADJUSTED_SENSIBLE_RATING: &str =
    "<AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>";

fn hrv_block(sensible_rating: &str) -> String {
    ventilation_fan_block("heat recovery ventilator", sensible_rating)
}

fn erv_block(recovery_ratings: &str) -> String {
    ventilation_fan_block("energy recovery ventilator", recovery_ratings)
}

fn balanced_block() -> String {
    ventilation_fan_block("balanced", "")
}

/// The seasonal run configuration: `days` days from midnight local, no
/// warm-up (both runs of a comparison must start from the same
/// construction state), the frame report at full verbosity.
fn seasonal_sim_toml(month: u32, day: u32, days: i64) -> String {
    format!(
        r#"
start_time = "2023-{month:02}-{day:02}T00:00:00-07:00"
duration = {}
time_res = 900
output_chunk_size = 128
warmup = "disabled"

[[reports]]
name = "frame"
selection = {{ verbosity = 8 }}
destination = "memory"
"#,
        days * 86_400
    )
}

/// A fixture weather file as its path input.
fn fixture_weather(relative: &str) -> WeatherInput {
    WeatherInput::Path(project_root().join(relative))
}

/// The dwelling a real HPXML document builds: the parity fixture's
/// building with its ventilation fan replaced by `fan_block`, through the
/// production entry point. The fixture's gas furnace and air conditioner
/// are the conditioning system whose loads the ventilation recovery
/// feeds.
fn hpxml_dwelling(
    fan_block: &str,
    weather: WeatherInput,
    month: u32,
    day: u32,
    days: i64,
) -> Dwelling {
    let fixture = project_root().join(HPXML_FIXTURE);
    let xml = std::fs::read_to_string(fixture.join("building.xml"))
        .expect("the fixture building must be readable");
    let fan_start = xml
        .find("<MechanicalVentilation>")
        .expect("the fixture building declares a mechanical ventilation block");
    let fan_end = xml
        .find("</MechanicalVentilation>")
        .expect("the fan block closes")
        + "</MechanicalVentilation>".len();
    let patched = format!("{}{}{}", &xml[..fan_start], fan_block, &xml[fan_end..]);
    assert_ne!(xml, patched, "the fan swap must change the document");
    // The checked-in 24 kW unit never wets its coil at that part load, so
    // it removes no latent heat and no ventilation latent effect could
    // reach the frames. The variant right-sizes the unit so the coil's
    // condensation carries the latent load the comparison reads.
    let patched = patched.replace("<CoolingCapacity>24000.0", "<CoolingCapacity>7000.0");
    assert!(
        patched.contains("<CoolingCapacity>7000.0"),
        "the fixture's cooling capacity must right-size in the variant"
    );

    // `from_config` parses the document during the build, so the temp
    // file's lifetime ends with this call.
    let dir = tempfile::tempdir().expect("temp dir for the patched building");
    let hpxml_path = dir.path().join("building-ventilation.xml");
    std::fs::write(&hpxml_path, &patched).expect("the patched building must be writable");
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather,
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&seasonal_sim_toml(month, day, days))
                .expect("sim config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    })
    .expect("the dwelling builds from the patched HPXML")
}

/// The ventilation unit's per-step recovery channels, read from the
/// equipment's own telemetry after the step that produced them. The
/// recovery channels are signed: they are the recovery's own work on the
/// supply stream, positive when it warms or humidifies the supply
/// relative to the outdoor air, negative when it saves cooling or
/// dehumidifies.
struct VentilationStepTelemetry {
    sensible_recovery_w: f64,
    latent_recovery_w: f64,
    defrost_fraction: f64,
    bypass_active: f64,
    supply_fan_power_w: f64,
    exhaust_fan_power_w: f64,
}

/// One stepped run: the per-step ventilation telemetry and the finished
/// run's frames. Every step is the real production step path, and the
/// telemetry is the equipment's own published state, so a channel the
/// dwelling stopped producing shows up as a missing step value.
fn stepped_run(
    fan_block: &str,
    weather: WeatherInput,
    month: u32,
    day: u32,
    days: i64,
) -> (Vec<VentilationStepTelemetry>, Arc<RunResult>, Dwelling) {
    let mut dwelling = hpxml_dwelling(fan_block, weather, month, day, days);
    let series = stepped_telemetry(&mut dwelling);
    let run = dwelling.finish().expect("the run finishes");
    (series, run, dwelling)
}

/// Steps the dwelling through its horizon, reading the ventilation unit's
/// own telemetry after every step.
fn stepped_telemetry(dwelling: &mut Dwelling) -> Vec<VentilationStepTelemetry> {
    let mut series = Vec::new();
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the stepped run succeeds");
        let fan = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Ventilation Fan")
            .expect("the ventilation fan joins the roster");
        let telemetry = fan.telemetry();
        let channel = |key: &str| {
            telemetry
                .get(key)
                .unwrap_or_else(|| panic!("the ventilation unit publishes {key} every step"))
        };
        series.push(VentilationStepTelemetry {
            sensible_recovery_w: channel(tk::SENSIBLE_RECOVERY_W),
            latent_recovery_w: channel(tk::LATENT_RECOVERY_W),
            defrost_fraction: channel(tk::VENT_DEFROST_FRACTION),
            bypass_active: channel(tk::BYPASS_ACTIVE),
            supply_fan_power_w: channel(tk::VENT_SUPPLY_FAN_POWER_W),
            exhaust_fan_power_w: channel(tk::VENT_EXHAUST_FAN_POWER_W),
        });
    }
    series
}

/// One stepped run of the override scenarios: the per-step ventilation
/// telemetry, the finished run's frames, and the dwelling whose resolved
/// model reads the landed overrides back.
fn stepped_override_run(
    ventilation: serde_json::Value,
    overrides: Option<serde_json::Value>,
    weather: WeatherInput,
) -> (Vec<VentilationStepTelemetry>, Arc<RunResult>, Dwelling) {
    let mut dwelling = fan_override_dwelling(ventilation, overrides, weather);
    let series = stepped_telemetry(&mut dwelling);
    let run = dwelling.finish().expect("the run finishes");
    (series, run, dwelling)
}

/// The air conditioner's latent cooling (W) summed in magnitude over a
/// run's frames: the latent load the indoor humidity ratio drives.
fn latent_cooling_sum(run: &RunResult) -> f64 {
    sum_abs(frame_column(run, "Air Conditioner Latent Gains (W)"))
}

/// The envelope's forced-ventilation heat gain (W) summed in magnitude
/// over a run's frames: the sensible load the recovery effectiveness
/// scales.
fn forced_ventilation_magnitude(run: &RunResult) -> f64 {
    sum_abs(frame_column(
        run,
        "Forced Ventilation Heat Gain - Indoor (W)",
    ))
}

fn sum_abs(values: Vec<f64>) -> f64 {
    values.into_iter().map(f64::abs).sum()
}

/// Both ERV rating forms (SRE/TRE and ASRE/ATRE) recover latent heat and
/// lower the air conditioner's latent cooling load against an HPXML HRV
/// with the same rated flow and the same derived sensible effectiveness.
/// Each HRV shares its ERV's sensible-axis rating, so each pair's runs
/// differ only on the latent axis: whatever the ERV sheds is the latent
/// recovery's own work.
#[test]
fn an_erv_lowers_the_humid_summer_latent_load_against_an_equivalent_hrv() {
    let hrv_adjusted = stepped_run(
        &hrv_block(ADJUSTED_SENSIBLE_RATING),
        fixture_weather(HUMID_SUMMER_EPW),
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let erv_adjusted = stepped_run(
        &erv_block(
            "<AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
                    <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
        ),
        fixture_weather(HUMID_SUMMER_EPW),
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let hrv_standard = stepped_run(
        &hrv_block("<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>"),
        fixture_weather(HUMID_SUMMER_EPW),
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let erv_standard = stepped_run(
        &erv_block(
            "<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                    <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
        ),
        fixture_weather(HUMID_SUMMER_EPW),
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );

    // Non-zero latent recovery: the derived latent effectiveness reaches
    // the equipment's per-step recovery channel. The channel is signed
    // (the recovery's moisture work on the supply stream), so the humid
    // summer's dehumidification reads negative; the magnitude is the
    // recovery's own work.
    for (label, run) in [("ASRE/ATRE", &erv_adjusted), ("SRE/TRE", &erv_standard)] {
        let recovered: f64 = run.0.iter().map(|s| s.latent_recovery_w.abs()).sum();
        assert!(
            run.0.iter().any(|s| s.latent_recovery_w != 0.0) && recovered > 0.0,
            "the {label} ERV must recover latent heat under humid summer \
             conditions, got total {recovered} W"
        );
    }

    let hrv_load = latent_cooling_sum(&hrv_adjusted.1);
    let adjusted_load = latent_cooling_sum(&erv_adjusted.1);
    assert!(
        hrv_load > 0.0,
        "the HRV run must carry a nonzero latent cooling load, got {hrv_load}"
    );
    assert!(
        adjusted_load < hrv_load,
        "the ASRE/ATRE ERV's latent cooling load must sit strictly below the \
         equivalent HRV's, got {adjusted_load} vs {hrv_load}"
    );
    let standard_load = latent_cooling_sum(&erv_standard.1);
    let standard_hrv_load = latent_cooling_sum(&hrv_standard.1);
    assert!(
        standard_load < standard_hrv_load,
        "the SRE/TRE ERV's latent cooling load must sit strictly below the \
         equivalent HRV's, got {standard_load} vs {standard_hrv_load}"
    );
}

/// Under cold winter conditions the ERV keeps its sensible recovery and
/// its frost derating, and the recovered flow reaches the envelope: the
/// forced-ventilation load shrinks against the same winter with a
/// zero-recovery balanced fan.
#[test]
fn an_erv_keeps_sensible_recovery_and_frost_derating_in_cold_winter() {
    let (erv_series, erv_run, _) = stepped_run(
        &erv_block(
            "<AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
                    <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
        ),
        fixture_weather(FIXTURE_WINTER_EPW),
        WINTER_MONTH,
        WINTER_START_DAY,
        WINTER_DAYS,
    );
    assert!(
        erv_series
            .iter()
            .any(|s| s.defrost_fraction > 0.0 && s.sensible_recovery_w > 0.0),
        "cold outdoor air must frost-derate the core while it still recovers \
         sensible heat, got defrost and recovery series {:?}",
        erv_series
            .iter()
            .map(|s| (s.defrost_fraction, s.sensible_recovery_w))
            .collect::<Vec<_>>()
    );

    let (_, balanced_run, _) = stepped_run(
        &balanced_block(),
        fixture_weather(FIXTURE_WINTER_EPW),
        WINTER_MONTH,
        WINTER_START_DAY,
        WINTER_DAYS,
    );
    let erv_gain = forced_ventilation_magnitude(&erv_run);
    let balanced_gain = forced_ventilation_magnitude(&balanced_run);
    assert!(
        balanced_gain > 0.0,
        "the winter run must carry a nonzero forced-ventilation load, got {balanced_gain}"
    );
    assert!(
        erv_gain < balanced_gain,
        "the ERV's recovered flow must shrink the winter ventilation load \
         against the zero-recovery fan, got {erv_gain} vs {balanced_gain}"
    );
}

/// A `<FanType>balanced</FanType>` dwelling runs with no heat-recovery
/// core in both seasons: zero sensible recovery, zero latent recovery, no
/// defrost, no bypass, and an even 50/50 supply/exhaust fan-power split,
/// with the solver's own ventilation configuration never inheriting the
/// HRV default's 70% recovery.
#[test]
fn a_balanced_fan_stays_recovery_free_in_both_seasons() {
    for (label, weather, month, day, days) in [
        (
            "winter",
            fixture_weather(FIXTURE_WINTER_EPW),
            WINTER_MONTH,
            WINTER_START_DAY,
            WINTER_DAYS,
        ),
        (
            "summer",
            fixture_weather(HUMID_SUMMER_EPW),
            SUMMER_MONTH,
            SUMMER_START_DAY,
            SUMMER_DAYS,
        ),
    ] {
        let (series, _, dwelling) = stepped_run(&balanced_block(), weather, month, day, days);
        for (step, s) in series.iter().enumerate() {
            assert_eq!(
                s.sensible_recovery_w, 0.0,
                "step {step}: the {label} balanced fan must not recover sensible heat"
            );
            assert_eq!(
                s.latent_recovery_w, 0.0,
                "step {step}: the {label} balanced fan must not recover latent heat"
            );
            assert_eq!(
                s.defrost_fraction, 0.0,
                "step {step}: the {label} balanced fan has no core to frost-protect"
            );
            assert_eq!(
                s.bypass_active, 0.0,
                "step {step}: the {label} balanced fan has no core to bypass"
            );
            assert!(
                s.supply_fan_power_w > 0.0 && s.supply_fan_power_w == s.exhaust_fan_power_w,
                "step {step}: the {label} balanced fan must split its power evenly, \
                 got supply {} and exhaust {} W",
                s.supply_fan_power_w,
                s.exhaust_fan_power_w
            );
        }
        let ventilation = &dwelling.thermal_solver().config().ventilation;
        assert!(
            ventilation.balanced
                && ventilation.sensible_recovery_efficiency == 0.0
                && ventilation.latent_recovery_efficiency == 0.0,
            "the {label} solver's ventilation configuration must stay recovery-free, \
             got {:?}",
            ventilation
        );
    }
}

/// An HPXML HRV or ERV declares no bypass fields, so neither ever actuates a
/// bypass damper: the economizer is strictly opt-in, and the warm summer
/// window whose outdoor temperatures span the old 18..24 °C default band must
/// still recover heat. This is the end-to-end form of the default-disabled
/// reproducer at the production HPXML entry point.
#[test]
fn an_hpxml_hrv_and_erv_never_bypass_without_an_explicit_opt_in() {
    for (label, fan_block) in [
        (
            "HRV",
            hrv_block("<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>"),
        ),
        (
            "ERV",
            erv_block(
                "<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
            ),
        ),
    ] {
        let (series, _, _) = stepped_run(
            &fan_block,
            fixture_weather(HUMID_SUMMER_EPW),
            SUMMER_MONTH,
            SUMMER_START_DAY,
            SUMMER_DAYS,
        );
        assert!(
            series.iter().any(|s| s.sensible_recovery_w != 0.0),
            "the {label} must recover sensible heat in the summer window"
        );
        for (step, s) in series.iter().enumerate() {
            assert_eq!(
                s.bypass_active, 0.0,
                "step {step}: an HPXML {label} with no bypass opt-in must never bypass"
            );
        }
    }
}

// ===========================================================================
// The opt-in economizer bypass: the override layer couples into the run
// ===========================================================================
//
// An HPXML document never configures the bypass (the resolver passes no
// bypass fields), so the only path that actuates the damper is the
// dwelling-level override layer landing the full three-field opt-in on the
// fan's typed config. The scenarios below run it on a synthetic weather
// year holding one constant outdoor condition, so the bypass predicate's
// inputs are hermetic and its actuation and lockouts are readable step by
// step.

/// The one-day January scenario's occupied window in steps: the fixture's
/// heating setpoint holds the zone at 71 F from 06:00, so from noon the
/// zone temperature has long settled at 21.7 C, above the scenarios' 19 C
/// outdoor air and below every lockout's threshold.
const OCCUPIED_WINDOW: std::ops::Range<usize> = 48..88;

/// A synthetic weather year holding one constant dry bulb and dew point:
/// the hermetic outdoor condition each bypass scenario needs.
fn constant_weather(dry_bulb_c: f64, dew_point_c: f64) -> WeatherInput {
    let mut lines = vec![
        "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
        "DESIGN CONDITIONS,0".to_string(),
        "GROUND TEMPERATURES,0".to_string(),
        "TYPICAL/EXTREME PERIODS,0".to_string(),
        "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0".to_string(),
        "COMMENTS 1,synthetic".to_string(),
        "COMMENTS 2,synthetic".to_string(),
        "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
    ];
    use chrono::{Datelike, Timelike};
    let mut timestamp = chrono::NaiveDate::from_ymd_opt(2023, 1, 1)
        .expect("valid date")
        .and_hms_opt(0, 0, 0)
        .expect("valid time");
    for _ in 0..8760 {
        let row = [
            timestamp.year().to_string(),
            timestamp.month().to_string(),
            timestamp.day().to_string(),
            (timestamp.hour() + 1).to_string(),
            "0".to_string(),
            "A0A0A0A0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0*0".to_string(),
            dry_bulb_c.to_string(),
            dew_point_c.to_string(),
            "50".to_string(),
            "101325".to_string(),
            "0".to_string(),
            "0".to_string(),
            "300".to_string(),
            "100".to_string(),
            "200".to_string(),
            "50".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "180".to_string(),
            "3.5".to_string(),
            "4".to_string(),
            "4".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        ];
        lines.push(row.join(","));
        timestamp += chrono::Duration::hours(1);
    }
    WeatherInput::Text {
        content: lines.join("\n").into(),
        format: WeatherFormat::Epw,
    }
}

/// The full three-field bypass opt-in as the dwelling-level override layer
/// addressed to the fan.
fn bypass_overrides(
    min_outdoor_c: f64,
    max_outdoor_c: f64,
    indoor_floor_c: f64,
) -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "Ventilation Fan": {
            "bypass_temp_min_c": min_outdoor_c,
            "bypass_temp_max_c": max_outdoor_c,
            "bypass_indoor_min_temp_c": indoor_floor_c,
        }
    }))
}

/// A resolved parameter the dwelling's model reports for the ventilation fan.
fn resolved_fan_parameter(dwelling: &Dwelling, parameter: &str) -> f64 {
    dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|eq| eq.name == "Ventilation Fan")
        .expect("the ventilation fan's resolved parameters are published")
        .parameters
        .iter()
        .find(|p| p.name == parameter)
        .unwrap_or_else(|| {
            panic!("the ventilation fan publishes the {parameter} resolved parameter")
        })
        .value
}

/// Whether the ventilation fan's resolved model reports a parameter at all.
fn resolves_fan_parameter(dwelling: &Dwelling, parameter: &str) -> bool {
    dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|eq| eq.name == "Ventilation Fan")
        .expect("the ventilation fan's resolved parameters are published")
        .parameters
        .iter()
        .any(|p| p.name == parameter)
}

/// An HPXML HRV whose document declares no bypass keeps its rated recovery
/// in circuit at warm shoulder-season outdoor temperatures: no damper ever
/// actuates (the old 18..24 C default would have actuated one at 23.5 C),
/// and the 0.76 SRE core delivers materially less unrecovered ventilation
/// load than an otherwise identical 0.01 SRE unit.
#[test]
fn an_hpxml_hrv_keeps_its_rated_recovery_at_warm_shoulder_outdoor_temperatures() {
    for outdoor_c in [23.5, 24.5] {
        let weather = constant_weather(outdoor_c, outdoor_c - 10.0);
        let rated = stepped_run(
            &hrv_block("<SensibleRecoveryEfficiency>0.76</SensibleRecoveryEfficiency>"),
            weather.clone(),
            WINTER_MONTH,
            WINTER_START_DAY,
            1,
        );
        let weak = stepped_run(
            &hrv_block("<SensibleRecoveryEfficiency>0.01</SensibleRecoveryEfficiency>"),
            weather,
            WINTER_MONTH,
            WINTER_START_DAY,
            1,
        );
        for (label, run, sre) in [("0.76 SRE", &rated, 0.76), ("0.01 SRE", &weak, 0.01)] {
            let expected = hares_physics::ventilation::derive_hrv_erv_effectiveness(
                hares_physics::ventilation::SensibleRecoveryRating::Sre(sre),
                None,
                RATED_FLOW_CFM * hares_physics::constants::CFM_TO_M3_S,
                RATED_FAN_POWER_W,
            )
            .expect("the fixture's recovery rating is physical");
            assert_eq!(
                run.2
                    .thermal_solver()
                    .config()
                    .ventilation
                    .sensible_recovery_efficiency,
                expected.sensible,
                "the {label} HRV's derived rated effectiveness must reach the envelope \
                 unchanged at {outdoor_c} C outdoor"
            );
            for (step, s) in run.0.iter().enumerate() {
                assert_eq!(
                    s.bypass_active, 0.0,
                    "step {step}: the {label} HRV with no bypass opt-in must never bypass \
                     at {outdoor_c} C outdoor"
                );
            }
        }
        let rated_recovery: f64 = rated.0.iter().map(|s| s.sensible_recovery_w.abs()).sum();
        let weak_recovery: f64 = weak.0.iter().map(|s| s.sensible_recovery_w.abs()).sum();
        assert!(
            weak_recovery > 0.0 && rated_recovery > 2.0 * weak_recovery,
            "the 0.76 SRE core must keep its rated recovery working at {outdoor_c} C \
             outdoor against the 0.01 SRE twin, got {rated_recovery} W vs {weak_recovery} W"
        );
        let rated_gain = forced_ventilation_magnitude(&rated.1);
        let weak_gain = forced_ventilation_magnitude(&weak.1);
        assert!(
            weak_gain > 0.0 && rated_gain < 0.7 * weak_gain,
            "the 0.76 SRE HRV's unrecovered ventilation load must sit materially below \
             the 0.01 SRE twin's at {outdoor_c} C outdoor, got {rated_gain} vs {weak_gain}"
        );
    }
}

/// A full three-field bypass override lands through the real override layer
/// and actuates the damper across the occupied window: the effective
/// recovery zeroes, the supply fan runs at its bypass fraction, and the
/// envelope's unrecovered ventilation exchange grows against the same
/// dwelling without the override.
#[test]
fn a_full_bypass_override_actuates_free_cooling_and_couples_to_the_envelope() {
    let weather = constant_weather(19.0, 9.0);
    let ventilation = hrv_payload(None, None);
    let (on_series, on_run, on_dwelling) = stepped_override_run(
        ventilation.clone(),
        bypass_overrides(17.0, 26.0, 10.0),
        weather.clone(),
    );
    let (off_series, off_run, off_dwelling) = stepped_override_run(ventilation, None, weather);

    // The override landed: the resolved model reports the configured band,
    // and the unconfigured twin reports the bypass off with no thresholds.
    assert_eq!(
        resolved_fan_parameter(&on_dwelling, "bypass_configured"),
        1.0,
        "the override must configure the fan's bypass"
    );
    for (parameter, expected) in [
        ("bypass_temp_min_c", 17.0),
        ("bypass_temp_max_c", 26.0),
        ("bypass_indoor_min_temp_c", 10.0),
    ] {
        assert_eq!(
            resolved_fan_parameter(&on_dwelling, parameter),
            expected,
            "the override's {parameter} threshold must read back"
        );
    }
    assert_eq!(
        resolved_fan_parameter(&off_dwelling, "bypass_configured"),
        0.0,
        "the fan without the override must stay unconfigured"
    );
    assert!(
        !resolves_fan_parameter(&off_dwelling, "bypass_temp_min_c"),
        "an unconfigured bypass publishes no threshold parameters"
    );

    // The scenario: the zone sat above the 19 C outdoor air and above the
    // 10 C floor through the occupied window, so the predicate's direction
    // and floor tests genuinely passed there.
    let indoor = frame_column(&on_run, "Temperature - Indoor (C)");
    for step in OCCUPIED_WINDOW {
        assert!(
            indoor[step] > 19.0,
            "step {step}: the zone must sit above the 19 C outdoor air, got {}",
            indoor[step]
        );
        assert_eq!(
            on_series[step].bypass_active, 1.0,
            "step {step}: the configured bypass must actuate in the occupied window"
        );
        assert_eq!(
            on_series[step].sensible_recovery_w, 0.0,
            "step {step}: the bypass must zero the effective recovery"
        );
        assert!(
            (on_series[step].supply_fan_power_w - 0.6 * off_series[step].supply_fan_power_w).abs()
                < 1e-9,
            "step {step}: the bypass must scale the supply fan to its 0.6 fraction, \
             got {} against {} W",
            on_series[step].supply_fan_power_w,
            off_series[step].supply_fan_power_w
        );
        assert_eq!(
            off_series[step].bypass_active, 0.0,
            "step {step}: the same fan without the override must never bypass"
        );
    }
    // The bypassed core's unrecovered exchange reaches the envelope: the
    // solver's ventilation load grows once the damper opens.
    let on_gain = forced_ventilation_magnitude(&on_run);
    let off_gain = forced_ventilation_magnitude(&off_run);
    assert!(
        on_gain > off_gain,
        "the bypassed run's unrecovered ventilation exchange must exceed the \
         recovering twin's, got {on_gain} vs {off_gain}"
    );
}

/// A configured bypass stays put and the recovery core stays in circuit
/// when the thermodynamic gate locks the damper out: outdoor air warmer
/// than the zone the air conditioner holds, and an indoor comfort floor
/// above any temperature the zone reaches.
#[test]
fn a_configured_bypass_re_engages_recovery_when_locked_out() {
    for (label, overrides, weather, ceiling_c) in [
        (
            "outdoor air warmer than the zone",
            bypass_overrides(17.0, 40.0, 10.0),
            constant_weather(30.0, 15.0),
            30.0,
        ),
        (
            "the indoor comfort floor above the zone",
            bypass_overrides(17.0, 26.0, 40.0),
            constant_weather(19.0, 9.0),
            40.0,
        ),
    ] {
        let (series, run, _) = stepped_override_run(hrv_payload(None, None), overrides, weather);
        let indoor = frame_column(&run, "Temperature - Indoor (C)");
        let max_indoor = indoor.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max_indoor < ceiling_c,
            "the {label} scenario must hold the zone below the {ceiling_c} C lockout, \
             got {max_indoor} C"
        );
        for (step, s) in series.iter().enumerate() {
            assert_eq!(
                s.bypass_active, 0.0,
                "step {step}: the {label} lockout must keep the damper put"
            );
        }
        let recovered: f64 = series.iter().map(|s| s.sensible_recovery_w.abs()).sum();
        assert!(
            recovered > 0.0,
            "the {label} lockout must re-engage the recovery core, got {recovered} W"
        );
    }
}

/// A lower layer's configured bypass is disabled by a three-null override:
/// the damper never actuates where the configured twin's does, the recovery
/// core stays in circuit, and the resolved model reports the bypass
/// unconfigured with no threshold parameters.
#[test]
fn a_three_null_override_disables_the_lower_layer_configured_bypass() {
    let weather = constant_weather(19.0, 9.0);
    let mut ventilation = hrv_payload(None, None);
    ventilation["bypass_temp_min_c"] = serde_json::json!(17.0);
    ventilation["bypass_temp_max_c"] = serde_json::json!(26.0);
    ventilation["bypass_indoor_min_temp_c"] = serde_json::json!(10.0);
    let nulls = serde_json::json!({
        "Ventilation Fan": {
            "bypass_temp_min_c": serde_json::Value::Null,
            "bypass_temp_max_c": serde_json::Value::Null,
            "bypass_indoor_min_temp_c": serde_json::Value::Null,
        }
    });

    let (enabled_series, _, _) = stepped_override_run(ventilation.clone(), None, weather.clone());
    let (disabled_series, _, disabled_dwelling) =
        stepped_override_run(ventilation, Some(nulls), weather);

    // The scenario: the lower layer's bypass really actuates in the
    // occupied window, so the null run's silence is the override's own work.
    for step in OCCUPIED_WINDOW {
        assert_eq!(
            enabled_series[step].bypass_active, 1.0,
            "step {step}: the lower layer's configured bypass must actuate in the \
             occupied window"
        );
        assert_eq!(
            disabled_series[step].bypass_active, 0.0,
            "step {step}: the three-null override must disable the bypass"
        );
    }
    assert!(
        disabled_series.iter().any(|s| s.sensible_recovery_w != 0.0),
        "the disabled run's recovery core must stay in circuit"
    );
    assert_eq!(
        resolved_fan_parameter(&disabled_dwelling, "bypass_configured"),
        0.0,
        "the three-null override must read back as unconfigured"
    );
    assert!(
        !resolves_fan_parameter(&disabled_dwelling, "bypass_temp_min_c"),
        "a disabled bypass publishes no threshold parameters"
    );
}

/// An incomplete bypass override fails the dwelling build closed with the
/// missing fields named, rather than actuating a damper on a partial band.
#[test]
fn an_incomplete_bypass_override_fails_the_dwelling_build_closed() {
    for (label, overrides, missing) in [
        (
            "band-only",
            serde_json::json!({"Ventilation Fan": {"bypass_temp_min_c": 17.0}}),
            ["bypass_temp_max_c", "bypass_indoor_min_temp_c"].as_slice(),
        ),
        (
            "floorless band",
            serde_json::json!({
                "Ventilation Fan": {"bypass_temp_min_c": 17.0, "bypass_temp_max_c": 26.0}
            }),
            ["bypass_indoor_min_temp_c"].as_slice(),
        ),
    ] {
        let mut config = dwelling_config_with_weather(constant_weather(19.0, 9.0));
        config.settings.overrides = Some(overrides);
        let mut builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builds");
        builder.remove_equipment_by_end_use(&[EndUse::VENTILATION]);
        builder
            .add_equipment_spec(fan_spec(hrv_payload(None, None)))
            .expect("the ventilation spec joins the assembly");
        let err = builder
            .freeze()
            .and_then(|blueprint| blueprint.build())
            .err()
            .unwrap_or_else(|| panic!("the {label} bypass override must fail the build"));
        for field in missing {
            assert!(
                err.to_string().contains(field),
                "the {label} override's error must name the missing {field}: {err}"
            );
        }
    }
}
