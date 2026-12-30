//! A wired boiler and its indirect tank share one fluid loop, including
//! when the boiler's capacity is autosized.
//!
//! The wiring pass runs at resolve time, before autosizing; an autosized
//! boiler's typed config is rebuilt from its spec's raw parameters after
//! sizing, so the wired loop id must travel in those parameters to survive
//! the rebuild. Both tests read the pair's loop from the built dwelling's
//! fluid port declarations.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_equipment::{DHW_DEMAND_LOOP, EquipmentConfig, EquipmentRegistry};
use hares_types::{HaresError, LoopId, PortType};
use serde_json::json;
use tempfile::TempDir;

mod common;

#[path = "../../../tests/support/temp_file.rs"]
mod temp_file;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config(duration: Duration) -> SimulationConfig {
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
    }
}

fn dwelling_config(hpxml_path: PathBuf, sim: SimulationConfig) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, None, 100, None),
        zone_manifest: None,
    }
}

fn base_dhw_multiple_path() -> PathBuf {
    project_root().join("tests/fixtures/hpxml/ochre_samples/base-dhw-multiple.xml")
}

/// The OCHRE sample with the boiler's `HeatingCapacity` removed, so the
/// resolver flags the boiler for autosizing and its typed config is rebuilt
/// after sizing.
fn autosized_boiler_hpxml_path() -> (TempDir, PathBuf) {
    let xml =
        std::fs::read_to_string(base_dhw_multiple_path()).expect("base-dhw-multiple.xml reads");
    let capacity = "<HeatingCapacity>36000.0</HeatingCapacity>";
    let edited = xml.replacen(capacity, "", 1);
    assert_ne!(
        edited, xml,
        "the boiler's HeatingCapacity must be present in the fixture so the \
         test can remove it"
    );
    let (dir, path) = temp_file::temp_file("autosized-boiler-indirect-tank.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    (dir, path)
}

/// The OCHRE sample with the indirect tank's RelatedHVACSystem removed, so
/// the tank is unwired: the loop allocator assigns its loop id and the
/// WH-autosize rebuild must keep it.
fn unwired_tank_hpxml_path() -> (TempDir, PathBuf) {
    let xml =
        std::fs::read_to_string(base_dhw_multiple_path()).expect("base-dhw-multiple.xml reads");
    let wired = "<RelatedHVACSystem idref='HeatingSystem1'/>";
    let edited = xml.replacen(wired, "", 1);
    assert_ne!(
        edited, xml,
        "the fixture's tank carries RelatedHVACSystem so the test can remove it"
    );
    let (dir, path) = temp_file::temp_file("unwired-indirect-tank.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    (dir, path)
}

/// The declared fluid loop of the named equipment: its single fluid port,
/// excluding the shared DHW demand loop (which storage tanks declare in
/// addition to their supply loop).
fn supply_loop(dwelling: &Dwelling, equipment_type: &str) -> Option<LoopId> {
    dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().equipment_type.as_ref() == equipment_type)
        .flat_map(|eq| eq.ports().iter().copied())
        .filter(|p| p.port_type == PortType::Fluid)
        .filter(|p| p.loop_id != Some(DHW_DEMAND_LOOP))
        .map(|p| p.loop_id.expect("a fluid port declares a loop id"))
        .next()
}

fn assert_pair_shares_one_wired_loop(config: DwellingConfig) {
    let dwelling = Dwelling::from_config(config).expect("dwelling builds from the fixture");
    let boiler_loop = supply_loop(&dwelling, "Gas Boiler")
        .expect("the dwelling has a gas boiler with a fluid port");
    let tank_loop = supply_loop(&dwelling, "Indirect Tank")
        .expect("the dwelling has an indirect tank with a fluid port");
    assert_eq!(
        boiler_loop, tank_loop,
        "the boiler's fluid loop must be the tank's supply loop"
    );
    assert_ne!(
        boiler_loop,
        LoopId(0),
        "the pair's loop must be the wired loop, not the unassigned \
         LoopId(0) fallback"
    );
}

#[test]
fn autosized_boiler_keeps_its_indirect_tank_loop() {
    let (_dir, hpxml_path) = autosized_boiler_hpxml_path();
    assert_pair_shares_one_wired_loop(dwelling_config(hpxml_path, sim_config(Duration::hours(1))));
}

#[test]
fn wired_boiler_and_indirect_tank_share_the_wired_loop() {
    assert_pair_shares_one_wired_loop(dwelling_config(
        base_dhw_multiple_path(),
        sim_config(Duration::hours(1)),
    ));
}

/// An unwired autosized indirect tank keeps the loop id the allocator
/// assigned: the allocator mirrors the id into the tank's raw parameters
/// and the WH-autosize rebuild reads it back, instead of rebuilding the
/// typed config from the stale parameters and leaving the tank on the
/// unassigned LoopId(0).
#[test]
fn unwired_autosized_tank_keeps_its_allocated_loop() {
    let (_dir, hpxml_path) = unwired_tank_hpxml_path();
    let dwelling =
        Dwelling::from_config(dwelling_config(hpxml_path, sim_config(Duration::hours(1))))
            .expect("dwelling builds from the unwired-tank fixture");
    let tank_loop = supply_loop(&dwelling, "Indirect Tank")
        .expect("the dwelling has an indirect tank with a fluid port");
    assert_ne!(
        tank_loop,
        LoopId(0),
        "the tank's supply loop is the allocator's assigned id, not the \
         unassigned LoopId(0) sentinel"
    );
}

/// The sample's HPWH omits HeatingCapacity, so its typed config is rebuilt
/// after WH autosizing: the rebuild keeps the loop id the allocator
/// assigned, and the HPWH's supply port carries it.
#[test]
fn autosized_hpwh_keeps_its_allocated_supply_loop() {
    let dwelling = Dwelling::from_config(dwelling_config(
        base_dhw_multiple_path(),
        sim_config(Duration::hours(1)),
    ))
    .expect("dwelling builds from the sample");
    let hpwh_loop = supply_loop(&dwelling, "Heat Pump Water Heater")
        .expect("the dwelling has an HPWH with a fluid port");
    assert_ne!(
        hpwh_loop,
        LoopId(0),
        "the HPWH's supply loop is its allocated id, not the unassigned \
         LoopId(0) sentinel"
    );
}

/// The OCHRE `base.xml` sample on the shared Denver/BEopt fixture: its single
/// water heater declares a live supply loop but no boiler, so a live-added
/// indirect tank starts uncoupled.
fn base_live_config() -> DwellingConfig {
    dwelling_config(base_fixture_path(), sim_config(Duration::hours(2)))
}

fn base_fixture_path() -> PathBuf {
    project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml")
}

fn live_loop_ids(dwelling: &Dwelling) -> std::collections::BTreeSet<u16> {
    dwelling
        .fluid_solver
        .loop_types()
        .keys()
        .map(|id| id.0)
        .collect()
}

fn add_live_boiler(dwelling: &mut Dwelling, name: &str) -> LoopId {
    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Boiler", name))
        .expect("the live boiler joins and allocates a loop above the live declarations");
    supply_loop(dwelling, "Electric Boiler")
        .unwrap_or_else(|| panic!("the live boiler '{name}' declares its supply loop"))
}

#[test]
fn live_indirect_tank_requires_a_live_boiler_loop_and_never_invents_one() {
    let mut dwelling = Dwelling::from_config(base_live_config()).expect("base dwelling builds");
    let loops_before = live_loop_ids(&dwelling);
    let roster_before: Vec<(String, u32)> = dwelling
        .equipment()
        .iter()
        .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id.0))
        .collect();
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");

    // An uncoupled indirect tank (no boiler_loop_id) fails closed.
    let uncoupled = common::sample_equipment_spec(
        "Indirect Tank",
        "Uncoupled Tank",
        json!({"boiler_loop_id": null, "avg_water_draw_l_per_day": 150.0}),
    );
    let err = dwelling
        .add_equipment_spec(uncoupled)
        .expect_err("an uncoupled live indirect tank must fail closed");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. }),
        "expected RejectedEquipment, got: {err:?}"
    );
    assert!(
        err.to_string().contains("never invents"),
        "the refusal names the no-invented-loop contract: {err}"
    );
    assert_eq!(live_loop_ids(&dwelling), loops_before);
    assert_eq!(
        dwelling
            .save_checkpoint()
            .expect("checkpoint after uncoupled"),
        checkpoint_before
    );
    let roster_after: Vec<(String, u32)> = dwelling
        .equipment()
        .iter()
        .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id.0))
        .collect();
    assert_eq!(roster_after, roster_before);

    // A tank naming a nonexistent loop also fails closed and invents no loop.
    let dangling = common::sample_equipment_spec(
        "Indirect Tank",
        "Dangling Tank",
        json!({"boiler_loop_id": 4242, "avg_water_draw_l_per_day": 150.0}),
    );
    let err = dwelling
        .add_equipment_spec(dangling)
        .expect_err("a tank on an undeclared loop must fail closed");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. }),
        "{err:?}"
    );
    assert_eq!(live_loop_ids(&dwelling), loops_before);
    assert_eq!(
        dwelling
            .save_checkpoint()
            .expect("checkpoint after dangling"),
        checkpoint_before
    );

    // Coupled to a live boiler's fluid loop, the tank joins and shares it.
    dwelling.step().expect("pre-add step");
    let boiler_loop = add_live_boiler(&mut dwelling, "Live Boiler");
    let tank = common::sample_equipment_spec(
        "Indirect Tank",
        "Coupled Tank",
        json!({"boiler_loop_id": boiler_loop.0, "avg_water_draw_l_per_day": 150.0}),
    );
    dwelling
        .add_equipment_spec(tank)
        .expect("a live indirect tank coupled to a live boiler loop joins");
    let tank_loop = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Coupled Tank")
        .and_then(|eq| {
            eq.ports()
                .iter()
                .filter(|p| p.port_type == PortType::Fluid)
                .filter_map(|p| p.loop_id)
                .find(|id| *id != DHW_DEMAND_LOOP)
        })
        .expect("the coupled tank declares its boiler supply loop");
    assert_eq!(
        tank_loop, boiler_loop,
        "the indirect tank shares the live boiler's fluid loop"
    );
    dwelling.step().expect("the coupled tank steps cleanly");
}

#[test]
fn live_indirect_tank_rejects_a_non_boiler_fluid_loop() {
    let mut dwelling = Dwelling::from_config(base_live_config()).expect("base dwelling builds");
    let water_heater_loop = supply_loop(&dwelling, "Resistance Water Heater")
        .expect("the base home's water heater declares a non-boiler supply loop");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let tank = common::sample_equipment_spec(
        "Indirect Tank",
        "Tank On Water Heater Loop",
        json!({"boiler_loop_id": water_heater_loop.0, "avg_water_draw_l_per_day": 150.0}),
    );

    let err = dwelling
        .add_equipment_spec(tank)
        .expect_err("a water-heater supply loop is not a live boiler loop");
    assert!(
        err.to_string().contains("no live boiler"),
        "the refusal distinguishes a non-boiler loop: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected coupling leaves the dwelling unchanged"
    );
}

#[test]
fn live_indirect_tank_cannot_replace_the_boiler_it_depends_on() {
    let mut dwelling = Dwelling::from_config(base_live_config()).expect("base dwelling builds");
    let boiler_loop = add_live_boiler(&mut dwelling, "Only Boiler");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let tank = common::sample_equipment_spec(
        "Indirect Tank",
        "Uncoupled Replacement Tank",
        json!({"boiler_loop_id": boiler_loop.0, "avg_water_draw_l_per_day": 150.0}),
    );

    let err = match dwelling.replace_equipment_spec("Only Boiler", tank) {
        Ok(_) => panic!("the replacement must not strand its tank on the evicted boiler's loop"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("no live boiler"),
        "the refusal names the absent surviving boiler: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected replacement preserves the only boiler"
    );
}

#[test]
fn boiler_replacement_cannot_strand_an_existing_indirect_tank() {
    let mut dwelling = Dwelling::from_config(dwelling_config(
        base_dhw_multiple_path(),
        sim_config(Duration::hours(2)),
    ))
    .expect("the boiler and indirect-tank fixture builds");
    let boiler = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Boiler")
        .expect("the fixture carries its boiler")
        .descriptor()
        .name
        .clone();
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");

    let err = match dwelling.replace_equipment_spec(
        &boiler,
        common::live_matrix_spec("Electric Baseboard", "Non Boiler Replacement"),
    ) {
        Ok(_) => panic!("removing the only boiler must not strand the indirect tank"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("no live boiler"),
        "the refusal names the surviving indirect tank's missing boiler: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected boiler replacement preserves the coupled roster"
    );
}

#[test]
fn boiler_replacement_retaining_its_loop_preserves_the_indirect_tank() {
    let mut dwelling = Dwelling::from_config(dwelling_config(
        base_dhw_multiple_path(),
        sim_config(Duration::hours(2)),
    ))
    .expect("the boiler and indirect-tank fixture builds");
    let boiler = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Boiler")
        .expect("the fixture carries its boiler")
        .descriptor()
        .name
        .clone();
    let boiler_loop = supply_loop(&dwelling, "Gas Boiler").expect("the boiler loop is live");

    dwelling
        .replace_equipment_spec(
            &boiler,
            common::sample_equipment_spec(
                "Electric Boiler",
                &boiler,
                json!({"fraction_load_served": 0.0, "loop_id": boiler_loop.0}),
            ),
        )
        .expect("a replacement boiler retaining the tank's loop succeeds");
    assert_eq!(supply_loop(&dwelling, "Electric Boiler"), Some(boiler_loop));
    assert_eq!(supply_loop(&dwelling, "Indirect Tank"), Some(boiler_loop));
    dwelling
        .step()
        .expect("the coupled replacement roster steps");
}

#[test]
fn live_indirect_tank_replacement_shares_the_live_boiler_loop() {
    let mut dwelling = Dwelling::from_config(base_live_config()).expect("base dwelling builds");
    let boiler_loop = add_live_boiler(&mut dwelling, "Live Boiler");
    dwelling
        .add_equipment_spec(common::live_matrix_spec("Electric Baseboard", "Target"))
        .expect("target unit adds");
    dwelling.step().expect("pre-replace step");
    let tank = common::sample_equipment_spec(
        "Indirect Tank",
        "Replacement Tank",
        json!({"boiler_loop_id": boiler_loop.0, "avg_water_draw_l_per_day": 150.0}),
    );
    let old = dwelling
        .replace_equipment_spec("Target", tank)
        .expect("the indirect tank replaces the target on the live boiler loop");
    assert_eq!(old.descriptor().name, "Target");
    let tank_loop = supply_loop(&dwelling, "Indirect Tank")
        .expect("the replacement tank declares its boiler supply loop");
    assert_eq!(tank_loop, boiler_loop);
    dwelling.step().expect("the replacement tank steps cleanly");
}

/// The trait-object entrance obeys the same coupling contract as the spec
/// pipeline: a tank cannot join without a live boiler, and a boiler cannot
/// leave its surviving indirect tank without a heat source.
#[test]
fn trait_object_roster_changes_cannot_strand_an_indirect_tank() {
    let mut dwelling = Dwelling::from_config(base_live_config()).expect("base dwelling builds");
    let tank_config = EquipmentConfig::from_typed(
        "Uncoupled Trait Tank".to_string(),
        "Indirect Tank".to_string(),
        hares_equipment::IndirectTankConfig {
            equipment_id: None,
            zone_id: Some(1),
            boiler_loop_id: Some(1),
            tank_volume_m3: None,
            tank_height_m: None,
            ua_w_per_k: None,
            hx_ua_w_per_k: Some(150.0),
            setpoint_c: Some(52.0),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            draw_flow_rate_kg_s: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            boiler_loop_flow_rate_kg_s: None,
        },
    )
    .expect("trait tank config builds");
    let mut tank = EquipmentRegistry::new()
        .create("Indirect Tank", tank_config.clone())
        .expect("trait tank constructs");
    tank.init(&tank_config, dwelling.latest_env())
        .expect("trait tank initializes against its declared loop");

    let err = dwelling
        .add_equipment(tank)
        .expect_err("a trait-object indirect tank needs a live boiler loop");
    assert!(
        err.to_string().contains("no live boiler"),
        "the uncoupled trait tank refusal names the missing boiler: {err}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Uncoupled Trait Tank"),
        "the rejected trait tank never joins"
    );

    let mut coupled = Dwelling::from_config(dwelling_config(
        base_dhw_multiple_path(),
        sim_config(Duration::hours(2)),
    ))
    .expect("the boiler and indirect-tank fixture builds");
    let boiler = coupled
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Boiler")
        .expect("the fixture carries its boiler")
        .descriptor()
        .name
        .clone();
    let checkpoint_before = coupled.save_checkpoint().expect("checkpoint before");

    let err = match coupled.remove_equipment(&boiler) {
        Ok(_) => panic!("removing the only boiler must not strand its indirect tank"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("no live boiler"),
        "the removal refusal names the missing boiler: {err}"
    );
    assert_eq!(
        coupled.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "the rejected removal leaves the coupled roster unchanged"
    );
}

/// A legacy assembly's already-unwired tank does not make every unrelated
/// later roster change invalid; the guard rejects only new uncoupling.
#[test]
fn legacy_unwired_tank_permits_unrelated_roster_changes() {
    let (_dir, hpxml_path) = unwired_tank_hpxml_path();
    let mut dwelling =
        Dwelling::from_config(dwelling_config(hpxml_path, sim_config(Duration::hours(2))))
            .expect("the legacy unwired-tank dwelling builds");
    let bridge_config = EquipmentConfig::from_typed(
        "Unrelated Bridge".to_string(),
        "ProtocolBridge".to_string(),
        hares_equipment::ProtocolBridgeConfig::default(),
    )
    .expect("bridge config builds");
    let mut bridge = EquipmentRegistry::new()
        .create("Protocol Bridge", bridge_config.clone())
        .expect("bridge constructs");
    bridge
        .init(&bridge_config, dwelling.latest_env())
        .expect("bridge initializes");

    dwelling
        .add_equipment(bridge)
        .expect("an unrelated addition does not re-litigate the legacy tank");
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Unrelated Bridge"),
        "the unrelated equipment joins beside the legacy tank"
    );
}
