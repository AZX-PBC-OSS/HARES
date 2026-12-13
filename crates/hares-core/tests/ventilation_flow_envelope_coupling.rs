//! The envelope's mechanical-ventilation flow is the equipment's own
//! per-step flow, not a rated constant: `HoursInOperation` scales the fan
//! energy, the reported flow and the envelope's ventilation load
//! together, and the `balanced` field's resolved value is the one
//! derivation the envelope's recovery gate reads.

use arrow::array::Float64Array;
use arrow::record_batch::RecordBatch;
use hares_core::dwelling::DwellingBlueprintBuilder;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, RunResult};
use hares_input::{DefaultsSource, EquipmentSpec, InputSource, SimulationConfig, WeatherInput};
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

fn dwelling_config() -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(fixture.join("weather.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&sim_toml()).expect("sim config parses"),
            None,
            1,
            None,
        ),
    }
}

/// A dwelling whose ventilation fan is a typed HRV with the given
/// `hours_in_operation` and `balanced` fields; every other input is the
/// fixture's own.
fn built_dwelling(hours_in_operation: Option<f64>, balanced: Option<bool>) -> Dwelling {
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
    let typed = hares_equipment::EquipmentConfig::with_payload(
        "Ventilation Fan".to_string(),
        "Ventilation Fan".to_string(),
        hares_equipment::ConfigPayload::Typed {
            type_name: "Ventilation".to_string(),
            version: 1,
            data: data.clone(),
        },
    );
    let mut builder =
        DwellingBlueprintBuilder::from_config(dwelling_config()).expect("blueprint builds");
    builder.remove_equipment_by_end_use(&[EndUse::VENTILATION]);
    builder
        .add_equipment_spec(EquipmentSpec {
            name: "Ventilation Fan".to_string(),
            instance_name: None,
            fuel_type: FuelType::Electric,
            // The typed config serialized to its parameters, the form the
            // HPXML resolver's own specs carry: the schedule-source power
            // resolution reads the parameters map.
            parameters: data.as_object().cloned().unwrap_or_default(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
        })
        .expect("the ventilation spec joins the assembly");
    builder
        .freeze()
        .and_then(|blueprint| blueprint.build())
        .expect("dwelling builds")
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

/// The fixture's own weather year: deep winter for the frost-derating and
/// balanced-fan runs.
const FIXTURE_WINTER_EPW: &str = "tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/weather.epw";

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

/// The dwelling a real HPXML document builds: the parity fixture's
/// building with its ventilation fan replaced by `fan_block`, through the
/// production entry point. The fixture's gas furnace and air conditioner
/// are the conditioning system whose loads the ventilation recovery
/// feeds.
fn hpxml_dwelling(fan_block: &str, weather: &str, month: u32, day: u32, days: i64) -> Dwelling {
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
        weather: WeatherInput::Path(project_root().join(weather)),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&seasonal_sim_toml(month, day, days))
                .expect("sim config parses"),
            None,
            1,
            None,
        ),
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
    weather: &str,
    month: u32,
    day: u32,
    days: i64,
) -> (Vec<VentilationStepTelemetry>, Arc<RunResult>, Dwelling) {
    let mut dwelling = hpxml_dwelling(fan_block, weather, month, day, days);
    let mut series = Vec::new();
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the stepped run succeeds");
        let fan = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Ventilation Fan")
            .expect("the HPXML fan joins the roster as the Ventilation Fan");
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
        HUMID_SUMMER_EPW,
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let erv_adjusted = stepped_run(
        &erv_block(
            "<AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
                    <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
        ),
        HUMID_SUMMER_EPW,
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let hrv_standard = stepped_run(
        &hrv_block("<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>"),
        HUMID_SUMMER_EPW,
        SUMMER_MONTH,
        SUMMER_START_DAY,
        SUMMER_DAYS,
    );
    let erv_standard = stepped_run(
        &erv_block(
            "<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                    <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
        ),
        HUMID_SUMMER_EPW,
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
        FIXTURE_WINTER_EPW,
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
        FIXTURE_WINTER_EPW,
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
            FIXTURE_WINTER_EPW,
            WINTER_MONTH,
            WINTER_START_DAY,
            WINTER_DAYS,
        ),
        (
            "summer",
            HUMID_SUMMER_EPW,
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
