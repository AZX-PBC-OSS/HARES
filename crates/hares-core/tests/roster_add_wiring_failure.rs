//! A roster add whose fluid-loop wiring cannot be planned is rejected with
//! the typed error and leaves the dwelling exactly as it was: the same
//! roster, the same equipment ids, the same next id and the same
//! checkpoint.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_equipment::{ElectricBoilerConfig, Equipment, EquipmentConfig, EquipmentRegistry};
use hares_types::{FluidType, HaresError};

mod common;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn config() -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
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
                start_time: denver_offset::denver_offset()
                    .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
                    .unwrap(),
                duration: Duration::hours(1),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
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
            },
            None,
            100,
            None,
        ),
        zone_manifest: None,
    }
}

fn boiler_on_loop(
    name: &str,
    loop_id: u16,
    fluid_type: FluidType,
    dwelling: &Dwelling,
) -> Box<dyn Equipment> {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Boiler".to_string(),
        ElectricBoilerConfig {
            zone_id: Some(1),
            loop_id: Some(loop_id),
            capacity_w: 0.0,
            fluid_type,
            // The fixture home already serves heating at 1.0; the added
            // boiler declares a zero fraction so the `(zone, axis)` aggregate
            // stays valid. This test exercises loop wiring, not allocation.
            fraction_load_served: Some(0.0),
            ..ElectricBoilerConfig::default()
        },
    )
    .expect("boiler config");
    let mut boiler = EquipmentRegistry::new()
        .create("Electric Boiler", config.clone())
        .expect("create boiler");
    boiler
        .init(&config, dwelling.latest_env())
        .expect("init boiler");
    boiler
}

fn roster(dwelling: &Dwelling) -> Vec<(String, u32)> {
    dwelling
        .equipment()
        .iter()
        .map(|e| {
            let d = e.descriptor();
            (d.name.clone(), d.id.0)
        })
        .collect()
}

fn dwelling_with_water_loop_7() -> Dwelling {
    let mut dwelling = Dwelling::from_config(config()).expect("build the dwelling");
    let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling);
    dwelling
        .add_equipment(water)
        .expect("the first declarer of loop 7 is accepted");
    dwelling
}

#[test]
fn an_unwirable_roster_add_is_rejected_and_leaves_the_dwelling_untouched() {
    let mut dwelling = dwelling_with_water_loop_7();
    let roster_before = roster(&dwelling);
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint");

    let glycol = boiler_on_loop("Boiler-Glycol", 7, FluidType::Glycol, &dwelling);
    let err = dwelling
        .add_equipment(glycol)
        .expect_err("a conflicting fluid on loop 7 cannot be wired");

    match &err {
        HaresError::RejectedEquipment { reason, .. } => assert!(
            matches!(**reason, HaresError::Envelope(_)),
            "the reason is the wiring error, got: {reason:?}"
        ),
        other => panic!("expected RejectedEquipment, got: {other:?}"),
    }
    assert_eq!(roster(&dwelling), roster_before);
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint"),
        checkpoint_before
    );

    // The rejected add consumed no equipment id: the next accepted add gets
    // the id it would have had if the rejected add had never happened.
    let next = boiler_on_loop("Boiler-Next", 8, FluidType::Water, &dwelling);
    dwelling
        .add_equipment(next)
        .expect("a wirable add succeeds");

    let mut reference = dwelling_with_water_loop_7();
    let next = boiler_on_loop("Boiler-Next", 8, FluidType::Water, &reference);
    reference
        .add_equipment(next)
        .expect("a wirable add succeeds");
    assert_eq!(roster(&dwelling), roster(&reference));
}

/// A live spec-backed add whose fluid-loop wiring cannot be planned is
/// rejected with the typed error and leaves the dwelling, its roster, the
/// next equipment id, and its checkpoint exactly as they were.
#[test]
fn a_spec_add_with_conflicting_fluid_loop_is_rejected_atomically() {
    let mut dwelling = Dwelling::from_config(config()).expect("build the dwelling");
    let existing_loop = dwelling
        .fluid_solver
        .loop_types()
        .keys()
        .map(|id| id.0)
        .find(|&id| id > 0 && id != hares_equipment::DHW_DEMAND_LOOP.0)
        .expect("fixture declares a live supply loop");
    let roster_before = roster(&dwelling);
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint");

    let spec = common::sample_equipment_spec(
        "Gas Boiler",
        "Conflicting Spec Boiler",
        serde_json::json!({
            "fraction_load_served": 0.0,
            "loop_id": existing_loop,
            "fluid_type": "Glycol"
        }),
    );
    let err = dwelling
        .add_equipment_spec(spec)
        .expect_err("a conflicting fluid loop cannot be wired");
    match &err {
        HaresError::RejectedEquipment { reason, .. } => assert!(
            matches!(**reason, HaresError::Envelope(_)),
            "the reason is the wiring conflict, got: {reason:?}"
        ),
        other => panic!("expected RejectedEquipment, got: {other:?}"),
    }
    assert_eq!(roster(&dwelling), roster_before);
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before
    );

    // The rejected add consumed no equipment id.
    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Baseboard", "Spec Next"))
        .expect("the next live spec add succeeds");
    let mut reference = Dwelling::from_config(config()).expect("reference dwelling");
    reference
        .add_equipment_spec(common::live_matrix_spec("Electric Baseboard", "Spec Next"))
        .expect("the reference live spec add succeeds");
    assert_eq!(roster(&dwelling), roster(&reference));
}
