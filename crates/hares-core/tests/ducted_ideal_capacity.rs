//! Assembled ducted ideal-mode capacity across the real `Dwelling` pipeline.
//!
//! The thermal solver solves for the post-DSE served-zone sensible demand, the
//! ducted equipment inverts that demand back to pre-DSE capacity, and the
//! served zone receives exactly the solved demand while the unconditioned duct
//! zone carries the distribution loss. These tests drive the real `Dwelling`
//! step pipeline (the thermal solver, the sequential HVAC allocation leg, the
//! equipment control and delivery, and the port read-back) rather than a
//! self-assembled graph of collaborators.
//!
//! The host is the two-zone HPXML sample home: a conditioned served zone and an
//! unconditioned attic that stays the modeled duct zone. Its own heating and
//! cooling systems are removed through the production roster API so the ducted
//! equipment under test is the only space-conditioning source. A unity-DSE
//! single-member run from the same initial state publishes the solver's demand,
//! which the ducted runs must meet.

use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::Dwelling;
use hares_equipment::{
    DuctConfig, ElectricFurnaceConfig, Equipment, EquipmentConfig, EquipmentRegistry,
    HeatPumpCommonConfig, HeatPumpHeaterConfig, HvacSetpointConfig,
};
use hares_types::telemetry_keys as tk;
use hares_types::{EndUse, OperatingMode, ZoneId};

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

/// The served zone the sample home conditions.
const SERVED_ZONE: ZoneId = ZoneId(1);
/// The sample home's unconditioned attic, which receives the duct loss.
const DUCT_ZONE: ZoneId = ZoneId(2);
const HEATING_SETPOINT_C: f64 = 21.0;
const TIME_RES_S: i64 = 900;
/// Long enough for the conditioned zone to reach its steady setpoint band.
const STEP_COUNT: usize = 20;
/// The last four steps must all sit at the setpoint for the run to count as
/// settled rather than merely passing through.
const SETTLED_STEPS: usize = 4;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The two-zone sample home through the production HPXML entry point with its
/// own heating and cooling systems removed, so the ducted equipment under test
/// is the only space-conditioning source.
fn ducted_host() -> Dwelling {
    let root = project_root();
    let mut dwelling = Dwelling::from_hpxml(
        &root.join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        &root.join("data/examples/BEopt_example_schedule.csv"),
        &root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 15, 10, 0, 0)
            .single()
            .expect("the sample start time parses"),
        Duration::seconds(TIME_RES_S),
        Duration::hours(6),
        None,
        &root.join("python/hares/defaults"),
    )
    .expect("the sample dwelling builds");
    dwelling
        .remove_equipment_by_end_use(&[EndUse::HVAC_HEATING, EndUse::HVAC_COOLING])
        .expect("the sample heating and cooling systems leave the roster");
    dwelling
}

/// A ducted electric furnace serving `fraction` of the heating axis with the
/// given heating DSE and rated capacity, its `(1 - dse)` loss routed to the
/// unconditioned duct zone.
fn add_ducted_furnace(
    dwelling: &mut Dwelling,
    name: &str,
    fraction: f64,
    dse: f64,
    capacity_w: f64,
) {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            zone_id: Some(SERVED_ZONE.0),
            capacity_w,
            eir: 1.0,
            fraction_load_served: Some(fraction),
            fan_power_w: Some(0.0),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(HEATING_SETPOINT_C),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ducts: DuctConfig {
                dse_heat: Some(dse),
                duct_zone_id: Some(DUCT_ZONE.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the ducted electric furnace config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Electric Furnace", config.clone())
        .expect("the ducted electric furnace creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the ducted electric furnace initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the ducted electric furnace joins the roster");
}

/// A ducted air-source heat pump with `backup_w` of electric-resistance backup,
/// the given heating DSE, and the given rated compressor capacity.
fn add_ducted_ashp(dwelling: &mut Dwelling, name: &str, dse: f64, hp_w: f64, backup_w: f64) {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(SERVED_ZONE.0),
                heating_capacity_w: Some(hp_w),
                heating_eir: Some(0.33),
                backup_capacity_w: Some(backup_w),
                backup_eir: Some(1.0),
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(HEATING_SETPOINT_C),
                    cooling_setpoint_c: Some(35.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig {
                    dse_heat: Some(dse),
                    duct_zone_id: Some(DUCT_ZONE.0),
                    ..Default::default()
                },
                ..Default::default()
            },
            er_lockout_temp_c: Some(10.0),
            max_oat_supplemental_c: Some(21.0),
            er_setpoint_offset_c: Some(3.0),
            ..Default::default()
        },
    )
    .expect("the ducted heat pump config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("ASHP Heater", config.clone())
        .expect("the ducted heat pump creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the ducted heat pump initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the ducted heat pump joins the roster");
}

fn equipment<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .map(Box::as_ref)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
}

/// The equipment's published post-DSE thermal delivery to its served zone.
fn delivered_w(dwelling: &Dwelling, name: &str) -> f64 {
    equipment(dwelling, name)
        .core_output()
        .flows
        .thermal_output_w
        .unwrap_or_else(|| panic!("'{name}' publishes thermal output"))
}

/// The equipment's published net electric draw.
fn electric_w(dwelling: &Dwelling, name: &str) -> f64 {
    equipment(dwelling, name)
        .core_output()
        .flows
        .electric_w
        .unwrap_or_else(|| panic!("'{name}' publishes electric power"))
        .net_consumption_w()
}

fn telemetry(dwelling: &Dwelling, name: &str, key: &str) -> f64 {
    equipment(dwelling, name)
        .telemetry()
        .get(key)
        .unwrap_or_else(|| panic!("'{name}' publishes '{key}'"))
}

fn operating_mode(dwelling: &Dwelling, name: &str) -> OperatingMode {
    OperatingMode::try_from(telemetry(dwelling, name, tk::OPERATING_MODE) as u8)
        .expect("the published operating mode code is known")
}

fn zone_temp_c(dwelling: &Dwelling, zone: ZoneId) -> f64 {
    dwelling
        .latest_env()
        .zones
        .iter()
        .find(|state| state.id == zone)
        .unwrap_or_else(|| panic!("the dwelling models zone {zone:?}"))
        .temperature_c
}

/// The coldest of the run's settled steps.
fn settled_min(series: &[f64]) -> f64 {
    series[series.len() - SETTLED_STEPS..]
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min)
}

/// The served load a single unity-DSE furnace solves from the sample home's
/// initial state. The solve is a property of the envelope and the target, not
/// of the equipment, so this is the demand every run below must meet.
fn solved_served_load() -> f64 {
    let mut unity = ducted_host();
    add_ducted_furnace(&mut unity, "Unity Furnace", 1.0, 1.0, 50_000.0);
    unity.step().expect("the unity-DSE dwelling steps");
    let solved = delivered_w(&unity, "Unity Furnace");
    assert!(
        solved > 0.0,
        "the unity-DSE solve must deliver heat from the sample home's initial state"
    );
    solved
}

/// A ducted electric furnace serves the full solved load (not `dse` of it),
/// deposits the `(1 - dse)` distribution loss into the unconditioned duct zone
/// under the `DuctLoss` category, and converges to the heating setpoint without
/// permanent droop.
#[test]
fn ducted_electric_furnace_reaches_setpoint_and_routes_duct_loss() {
    const DSE: f64 = 0.60;
    const CAPACITY_W: f64 = 20_000.0;

    let solved = solved_served_load();

    let mut dwelling = ducted_host();
    add_ducted_furnace(&mut dwelling, "Ducted Furnace", 1.0, DSE, CAPACITY_W);
    let duct_start_c = zone_temp_c(&dwelling, DUCT_ZONE);

    // Step 0 shares the unity twin's initial state, so the ducted unit must
    // serve the same solved load. A direct (non-inverted) feed would serve only
    // `dse` of it, its gross output would equal the solved load instead of its
    // pre-DSE inverse, and the duct loss would be short by the same factor.
    dwelling.step().expect("the dwelling steps");
    let served = delivered_w(&dwelling, "Ducted Furnace");
    let gross = electric_w(&dwelling, "Ducted Furnace");
    let duct_loss = dwelling.thermal_solver().component_gains().duct_loss_w;

    assert!(
        (served - solved).abs() <= 1e-6 * solved,
        "the ducted furnace must serve the solved load {solved}, got {served}"
    );
    assert!(
        (gross * DSE - solved).abs() <= 1e-6 * solved,
        "the gross output must be the pre-DSE inverse of the solved load: gross={gross}, dse={DSE}, solved={solved}"
    );
    let expected_loss = (1.0 - DSE) / DSE * solved;
    assert!(
        (duct_loss - expected_loss).abs() <= 1e-6 * expected_loss,
        "the DuctLoss category must carry the (1 - dse) share of the gross output: expected {expected_loss}, got {duct_loss}"
    );

    let mut zone_temps = vec![zone_temp_c(&dwelling, SERVED_ZONE)];
    let mut delivered = vec![served];
    for _ in 1..STEP_COUNT {
        dwelling.step().expect("the dwelling steps");
        zone_temps.push(zone_temp_c(&dwelling, SERVED_ZONE));
        delivered.push(delivered_w(&dwelling, "Ducted Furnace"));
    }

    let coldest = settled_min(&zone_temps);
    assert!(
        coldest >= HEATING_SETPOINT_C,
        "the ducted furnace must hold the setpoint without droop, coldest settled step {coldest} C: {zone_temps:?}"
    );
    assert!(
        delivered[delivered.len() - SETTLED_STEPS..]
            .iter()
            .all(|&watts| watts == 0.0),
        "the furnace must stop adding heat once the zone is above setpoint, delivered: {delivered:?}"
    );

    let duct_end_c = zone_temp_c(&dwelling, DUCT_ZONE);
    assert!(
        duct_end_c > duct_start_c,
        "the duct loss must warm the unconditioned duct zone: start {duct_start_c} C, end {duct_end_c} C"
    );
}

/// A ducted air-source heat pump with electric-resistance backup serves the
/// full solved load, engages backup when the pre-DSE demand exceeds the
/// compressor capacity (even while the post-DSE served load is at or below the
/// rated compressor capacity), and converges to the heating setpoint without
/// permanent droop.
#[test]
fn ducted_heat_pump_engages_backup_within_the_dse_scaled_band() {
    const DSE: f64 = 0.60;
    const HP_W: f64 = 1_200.0;
    const BACKUP_W: f64 = 20_000.0;

    let solved = solved_served_load();

    let mut dwelling = ducted_host();
    add_ducted_ashp(&mut dwelling, "Ducted Heat Pump", DSE, HP_W, BACKUP_W);

    let mut zone_temps = Vec::with_capacity(STEP_COUNT);
    let mut delivered = Vec::with_capacity(STEP_COUNT);
    let mut compressor = Vec::with_capacity(STEP_COUNT);
    let mut backup = Vec::with_capacity(STEP_COUNT);
    let mut modes = Vec::with_capacity(STEP_COUNT);
    for _ in 0..STEP_COUNT {
        dwelling.step().expect("the dwelling steps");
        zone_temps.push(zone_temp_c(&dwelling, SERVED_ZONE));
        delivered.push(dwelling.thermal_solver().component_gains().hvac_heating_w);
        compressor.push(telemetry(&dwelling, "Ducted Heat Pump", tk::HP_CAPACITY_W));
        backup.push(telemetry(&dwelling, "Ducted Heat Pump", tk::ER_CAPACITY_W));
        modes.push(operating_mode(&dwelling, "Ducted Heat Pump"));
    }

    // Step 0 shares the unity twin's initial state: the compressor and backup
    // together must close on the pre-DSE inverse of the solved load.
    let pre_dse = compressor[0] + backup[0];
    assert!(
        (pre_dse * DSE - solved).abs() <= 1e-6 * solved,
        "the compressor and backup must close on the pre-DSE demand: pre-dse={pre_dse}, dse={DSE}, solved={solved}"
    );
    assert!(
        (delivered[0] - solved).abs() <= 1e-6 * solved,
        "the ducted heat pump must serve the solved load {solved}, got {}",
        delivered[0]
    );

    let coldest = settled_min(&zone_temps);
    assert!(
        coldest >= HEATING_SETPOINT_C,
        "the ducted heat pump must hold the setpoint without droop, coldest settled step {coldest} C: {zone_temps:?}"
    );
    assert!(
        delivered[delivered.len() - SETTLED_STEPS..]
            .iter()
            .all(|&watts| watts == 0.0),
        "the heat pump must stop adding heat once the zone is above setpoint, delivered: {delivered:?}"
    );

    // A step where the post-DSE served load is at or below the rated compressor
    // capacity but its pre-DSE inverse exceeds it, while backup is engaged: the
    // compressor alone cannot meet the pre-DSE demand, so the unit must invert
    // the DSE and carry the residual on backup rather than delivering only
    // `dse` of the load.
    let band_step = (0..STEP_COUNT)
        .find(|&i| {
            delivered[i] > 0.0
                && delivered[i] <= HP_W
                && delivered[i] / DSE > HP_W
                && backup[i] > 0.0
        })
        .unwrap_or_else(|| {
            panic!(
                "the run must engage backup in the dse-scaled band, served loads: {delivered:?}, \
                 backup: {backup:?}"
            )
        });
    assert_eq!(
        modes[band_step],
        OperatingMode::HeatingHPAndER,
        "the unit must report combined heat-pump and backup operation in the band"
    );
}

/// Two ducted members of one sequential heating group split the solved load,
/// and a capacity-limited lead member cascades its nameplate saturation
/// shortfall to the next member so the served zone still receives the full
/// solved load.
#[test]
fn ducted_sequential_group_cascades_the_saturation_shortfall() {
    const DSE_0: f64 = 0.80;
    const DSE_1: f64 = 0.70;
    const CAP_0: f64 = 1_200.0;

    let solved = solved_served_load();

    let mut group = ducted_host();
    add_ducted_furnace(&mut group, "Member 0", 0.5, DSE_0, CAP_0);
    add_ducted_furnace(&mut group, "Member 1", 0.5, DSE_1, 50_000.0);
    group.step().expect("the two-member dwelling steps");

    let member_0 = delivered_w(&group, "Member 0");
    let member_1 = delivered_w(&group, "Member 1");

    let saturated = DSE_0 * CAP_0;
    assert!(
        (member_0 - saturated).abs() <= 1e-9,
        "the lead member must saturate at its nameplate served delivery {saturated}, got {member_0}"
    );

    // The next member receives the remaining load: the group's solved load
    // minus the lead member's actual delivery, which is larger than its
    // nominal half by the shortfall the lead member could not serve.
    let expected_member_1 = solved - saturated;
    assert!(
        (member_1 - expected_member_1).abs() <= 1e-6 * solved,
        "member 1 must receive the remaining load {expected_member_1}, got {member_1}"
    );
    assert!(
        member_1 > 0.5 * solved,
        "the saturation shortfall must cascade to member 1: member_1={member_1}, half={}",
        0.5 * solved
    );

    let served = group.thermal_solver().component_gains().hvac_heating_w;
    assert!(
        (served - solved).abs() <= 1e-6 * solved,
        "the group must deliver the full solved load {solved}, got {served}"
    );
}

/// A zero-DSE lead member fails closed to `0 W` and spills the full solved load
/// to the next member, so the served zone still receives the solved demand.
#[test]
fn ducted_sequential_group_spills_the_full_load_at_zero_dse() {
    const DSE_1: f64 = 0.70;

    let solved = solved_served_load();

    let mut group = ducted_host();
    add_ducted_furnace(&mut group, "Member 0", 0.5, 0.0, 50_000.0);
    add_ducted_furnace(&mut group, "Member 1", 0.5, DSE_1, 50_000.0);
    group.step().expect("the two-member dwelling steps");

    assert_eq!(
        delivered_w(&group, "Member 0"),
        0.0,
        "a zero-DSE member must fail closed to 0 W"
    );
    let member_1 = delivered_w(&group, "Member 1");
    assert!(
        (member_1 - solved).abs() <= 1e-6 * solved,
        "the zero-DSE shortfall must spill the full solved load {solved} to member 1, got {member_1}"
    );

    let served = group.thermal_solver().component_gains().hvac_heating_w;
    assert!(
        (served - solved).abs() <= 1e-6 * solved,
        "the group must deliver the full solved load {solved}, got {served}"
    );
}
