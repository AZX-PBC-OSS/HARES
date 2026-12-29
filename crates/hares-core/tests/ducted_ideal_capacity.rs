//! Assembled ducted ideal-mode capacity across the real `Dwelling` pipeline.
//!
//! The thermal solver solves for the post-DSE served-zone sensible demand, the
//! ducted equipment inverts that demand back to pre-DSE capacity, and the
//! served zone receives exactly the solved demand. Dynamic and modeled-static
//! tiers route their physical duct share to the unconditioned duct zone, while
//! an explicit DSE override discards that share outdoors. These tests drive
//! the real `Dwelling` step pipeline (the thermal solver, the sequential HVAC allocation leg, the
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
use hares_types::{DuctDistributionMode, DuctSealingUpdate, EndUse, OperatingMode, ZoneId};

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

#[path = "../../../tests/support/ducted_hpxml.rs"]
mod ducted_hpxml;

#[path = "../../../tests/support/latent_dynamic_furnace.rs"]
mod latent_dynamic_furnace_fixture;

use ducted_hpxml::DuctGeometry;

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
fn ducted_host_with_overrides(overrides: Option<serde_json::Value>) -> Dwelling {
    let root = project_root();
    let mut dwelling = Dwelling::from_hpxml(
        &root.join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        &root.join("data/examples/BEopt_example_schedule.csv"),
        &root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        hvac_assembled::fixture_start::denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 15, 10, 0, 0)
            .single()
            .expect("the sample start time parses"),
        Duration::seconds(TIME_RES_S),
        Duration::hours(6),
        overrides,
        &root.join("python/hares/defaults"),
    )
    .expect("the sample dwelling builds");
    dwelling
        .remove_equipment_by_end_use(&[EndUse::HVAC_HEATING, EndUse::HVAC_COOLING])
        .expect("the sample heating and cooling systems leave the roster");
    dwelling
}

fn ducted_host() -> Dwelling {
    ducted_host_with_overrides(None)
}

/// A ducted electric furnace serving `fraction` of the heating axis with the
/// given explicit heating DSE and rated capacity. The `(1 - dse)` share is
/// discarded outdoors rather than deposited into the modeled duct zone.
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

/// A ducted electric furnace carrying complete dynamic duct geometry, so
/// init resolves Tier 2 and the live duplex model routes physical DuctLoss.
fn add_dynamic_ducted_furnace(dwelling: &mut Dwelling, name: &str, capacity_w: f64) {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            zone_id: Some(SERVED_ZONE.0),
            capacity_w,
            eir: 1.0,
            fraction_load_served: Some(1.0),
            fan_power_w: Some(300.0),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(HEATING_SETPOINT_C),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ducts: DuctConfig {
                duct_zone_id: Some(DUCT_ZONE.0),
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
    .expect("the dynamic ducted electric furnace config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Electric Furnace", config.clone())
        .expect("the dynamic ducted electric furnace creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the dynamic ducted electric furnace initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the dynamic ducted electric furnace joins the roster");
}

/// A ducted electric furnace with static ASHRAE 152 geometry but no summed UA,
/// so init resolves Tier 3 `AlreadyModeled` and routes the physical duct share
/// into the modeled duct zone.
fn add_already_modeled_ducted_furnace(dwelling: &mut Dwelling, name: &str, capacity_w: f64) {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            zone_id: Some(SERVED_ZONE.0),
            capacity_w,
            eir: 1.0,
            fraction_load_served: Some(1.0),
            fan_power_w: Some(0.0),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(HEATING_SETPOINT_C),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ducts: DuctConfig {
                duct_zone_id: Some(DUCT_ZONE.0),
                duct_zone_type: Some("attic_vented".to_string()),
                duct_house_volume_m3: Some(340.0),
                duct_supply_leakage_frac: Some(0.10),
                duct_return_leakage_frac: Some(0.06),
                duct_supply_area_m2: Some(9.29),
                duct_return_area_m2: Some(4.65),
                duct_supply_r_m2_k_w: Some(1.76),
                duct_return_r_m2_k_w: Some(1.76),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the already-modeled ducted electric furnace config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Electric Furnace", config.clone())
        .expect("the already-modeled ducted electric furnace creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the already-modeled ducted electric furnace initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the already-modeled ducted electric furnace joins the roster");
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

/// A dynamic-duct air-source heat pump with ER backup and complete duct
/// geometry, so Tier 2 runs through the real dwelling pipeline.
fn add_dynamic_ducted_ashp(dwelling: &mut Dwelling, name: &str, hp_w: f64, backup_w: f64) {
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
                fan_power_w: Some(300.0),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(HEATING_SETPOINT_C),
                    cooling_setpoint_c: Some(35.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig {
                    duct_zone_id: Some(DUCT_ZONE.0),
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
            er_lockout_temp_c: Some(10.0),
            max_oat_supplemental_c: Some(21.0),
            er_setpoint_offset_c: Some(3.0),
            ..Default::default()
        },
    )
    .expect("the dynamic ducted heat pump config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("ASHP Heater", config.clone())
        .expect("the dynamic ducted heat pump creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the dynamic ducted heat pump initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the dynamic ducted heat pump joins the roster");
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

/// A Tier-1 explicit-DSE electric furnace serves the full solved load (not
/// `dse` of it), discards the `(1 - dse)` share outdoors with zero duct-zone
/// `DuctLoss`, and converges to the heating setpoint without permanent droop.
#[test]
fn ducted_electric_furnace_reaches_setpoint_and_discards_explicit_dse_loss() {
    const DSE: f64 = 0.60;
    const CAPACITY_W: f64 = 20_000.0;

    let solved = solved_served_load();

    let mut dwelling = ducted_host();
    add_ducted_furnace(&mut dwelling, "Ducted Furnace", 1.0, DSE, CAPACITY_W);

    // Step 0 shares the unity twin's initial state, so the ducted unit must
    // serve the same solved load. A direct (non-inverted) feed would serve only
    // `dse` of it, its gross output would equal the solved load instead of its
    // pre-DSE inverse, and the duct loss would be short by the same factor.
    dwelling.step().expect("the dwelling steps");
    let served = delivered_w(&dwelling, "Ducted Furnace");
    let gross = electric_w(&dwelling, "Ducted Furnace");
    let duct_loss = dwelling.thermal_solver().component_gains().duct_loss_w;
    let telemetry_loss = telemetry(&dwelling, "Ducted Furnace", tk::DUCT_LOSS_W);

    assert!(
        (served - solved).abs() <= 1e-6 * solved,
        "the ducted furnace must serve the solved load {solved}, got {served}"
    );
    assert!(
        (gross * DSE - solved).abs() <= 1e-6 * solved,
        "the gross output must be the pre-DSE inverse of the solved load: gross={gross}, dse={DSE}, solved={solved}"
    );
    assert_eq!(
        duct_loss, 0.0,
        "Tier-1 explicit DSE must deposit zero DuctLoss into the modeled duct zone"
    );
    let expected_outdoor_loss = (1.0 - DSE) * gross;
    assert!(
        (telemetry_loss - expected_outdoor_loss).abs() <= 1e-6 * expected_outdoor_loss,
        "the outdoor discard telemetry must equal (1 - dse) * gross: expected {expected_outdoor_loss}, got {telemetry_loss}"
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

    // The component-gain assertion above proves that no equipment DuctLoss
    // reaches the duct zone; the envelope may still move it independently.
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

/// Tier-2 dynamic ducted heating routes the physical duct-zone gain under
/// `DuctLoss`, reports live duct infiltration telemetry, and closes reverse
/// mass/energy consistency through the real dwelling pipeline.
#[test]
fn dynamic_ducted_furnace_routes_physical_duct_loss_and_infiltration() {
    let solved = solved_served_load();
    let mut dwelling = ducted_host();
    add_dynamic_ducted_furnace(&mut dwelling, "Dynamic Furnace", 50_000.0);
    dwelling.step().expect("the dwelling steps");

    let served_sensible = dwelling.thermal_solver().component_gains().hvac_heating_w;
    assert!(
        (served_sensible - solved).abs() <= 1e-4 * solved,
        "dynamic furnace must serve the solved sensible load {solved}, got {served_sensible}"
    );
    assert!(
        delivered_w(&dwelling, "Dynamic Furnace").is_finite(),
        "dynamic furnace core thermal output must be finite"
    );
    let duct_loss = dwelling.thermal_solver().component_gains().duct_loss_w;
    assert!(
        duct_loss.abs() > 1.0,
        "dynamic heating must deposit physical duct-zone gain, got {duct_loss}"
    );
    let telemetry_loss = telemetry(&dwelling, "Dynamic Furnace", tk::DUCT_LOSS_W);
    assert!(telemetry_loss > 0.0, "duct-loss telemetry must be positive");
    let infiltration = telemetry(&dwelling, "Dynamic Furnace", tk::DUCT_INFILTRATION_W);
    assert!(
        infiltration.is_finite(),
        "duct infiltration telemetry must be finite"
    );
}

/// The lightweight natural-ventilation preview supplies the live context a
/// dynamic-duct call decision needs before the single committing prepare.
#[test]
fn natural_ventilation_preview_enables_dynamic_ducted_heating_call() {
    let mut dwelling = ducted_host_with_overrides(Some(serde_json::json!({
        "natural_ventilation": {
            "mode": "forced_open",
            "open_fraction": 1.0,
            "close_on_hvac": true
        }
    })));
    add_dynamic_ducted_furnace(&mut dwelling, "Dynamic Furnace", 50_000.0);
    assert!(
        dwelling
            .thermal_solver()
            .natural_ventilation_closes_on_hvac()
    );
    assert!(
        !equipment(&dwelling, "Dynamic Furnace").preview_hvac_call(dwelling.latest_env()),
        "a dynamic-duct preview without any step context must fail closed"
    );

    let previews = dwelling.thermal_solver().preview_duct_context_calls();
    let prepares = dwelling.thermal_solver().full_prepare_calls();
    let result = dwelling.step().expect("the dynamic-duct dwelling steps");

    assert!(result.hvac_heating_w > 0.0);
    assert!(delivered_w(&dwelling, "Dynamic Furnace") > 0.0);
    assert_eq!(
        dwelling.thermal_solver().preview_duct_context_calls() - previews,
        1
    );
    assert_eq!(dwelling.thermal_solver().full_prepare_calls() - prepares, 1);
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the valid preview context leads to a call and closes the windows"
    );
}

/// Tier-3 static `AlreadyModeled` routing sends the duct share into the
/// modeled duct zone while discarding only the outdoor remainder.
#[test]
fn already_modeled_furnace_routes_duct_loss_to_modeled_zone() {
    let solved = solved_served_load();
    let mut dwelling = ducted_host();
    add_already_modeled_ducted_furnace(&mut dwelling, "Static Modeled Furnace", 50_000.0);
    dwelling.step().expect("the dwelling steps");

    let served = delivered_w(&dwelling, "Static Modeled Furnace");
    assert!(
        (served - solved).abs() <= 1e-4 * solved,
        "AlreadyModeled furnace must serve the solved load {solved}, got {served}"
    );
    let duct_loss = dwelling.thermal_solver().component_gains().duct_loss_w;
    assert!(
        duct_loss > 1.0,
        "AlreadyModeled must route a positive duct share into the modeled duct zone, got {duct_loss}"
    );
}

fn dynamic_step_snapshot(dwelling: &Dwelling, name: &str) -> Vec<u64> {
    let gains = dwelling.thermal_solver().component_gains();
    let unit = equipment(dwelling, name);
    let flows = &unit.core_output().flows;
    let mut values = vec![
        flows.thermal_output_w.unwrap_or(0.0).to_bits(),
        flows
            .electric_w
            .map(|power| power.net_consumption_w())
            .unwrap_or(0.0)
            .to_bits(),
        telemetry(dwelling, name, tk::DUCT_LOSS_W).to_bits(),
        telemetry(dwelling, name, tk::DUCT_INFILTRATION_W).to_bits(),
        gains.hvac_heating_w.to_bits(),
        gains.duct_loss_w.to_bits(),
    ];
    for zone in [SERVED_ZONE, DUCT_ZONE] {
        values.push(zone_temp_c(dwelling, zone).to_bits());
    }
    values
}

/// Dynamic heating checkpoints resume bitwise on the first post-restore step,
/// with the global checkpoint version unchanged and the furnace's duct-state
/// version advanced.
#[test]
fn dynamic_ducted_heating_checkpoints_resume_bitwise() {
    assert_eq!(hares_core::CHECKPOINT_VERSION, 43);
    assert_eq!(
        <hares_equipment::hvac::furnace::ElectricFurnace as Equipment>::checkpoint_version(),
        6
    );

    for (label, add) in [
        (
            "dynamic furnace",
            (|d: &mut Dwelling| add_dynamic_ducted_furnace(d, "Dynamic Furnace", 50_000.0))
                as fn(&mut Dwelling),
        ),
        (
            "dynamic heat pump",
            (|d: &mut Dwelling| add_dynamic_ducted_ashp(d, "Dynamic Heat Pump", 8_000.0, 8_000.0))
                as fn(&mut Dwelling),
        ),
    ] {
        let name = if label == "dynamic furnace" {
            "Dynamic Furnace"
        } else {
            "Dynamic Heat Pump"
        };
        let mut continuous = ducted_host();
        add(&mut continuous);
        for _ in 0..2 {
            continuous.step().expect("continuous pre-checkpoint step");
        }
        let mut interrupted = ducted_host();
        add(&mut interrupted);
        for _ in 0..2 {
            interrupted.step().expect("interrupted pre-checkpoint step");
        }
        let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
        let mut resumed = ducted_host();
        add(&mut resumed);
        resumed
            .load_checkpoint(checkpoint)
            .expect("checkpoint restores into a fresh dwelling");

        continuous.step().expect("continuous post-checkpoint step");
        resumed.step().expect("resumed post-checkpoint step");
        assert_eq!(
            dynamic_step_snapshot(&continuous, name),
            dynamic_step_snapshot(&resumed, name),
            "{label}: first post-restore step must match the continuous run bitwise"
        );
    }
}

// ---------------------------------------------------------------------------
// Synthetic HPXML dwellings matching the two dynamic duct geometries
// ---------------------------------------------------------------------------

fn synthetic_geometry_dwelling(
    geometry: &DuctGeometry,
    plant: &str,
    outdoor_c: f64,
) -> (tempfile::TempDir, Dwelling) {
    let hpxml = ducted_hpxml::synthetic_hpxml(geometry, plant);
    synthetic_document_dwelling(geometry.name, &hpxml, outdoor_c)
}

fn synthetic_document_dwelling(
    geometry_name: &str,
    hpxml: &str,
    outdoor_c: f64,
) -> (tempfile::TempDir, Dwelling) {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    let schedule_path = dir.path().join("schedule.csv");
    let weather_path = dir.path().join("weather.epw");
    std::fs::write(&hpxml_path, hpxml).expect("synthetic HPXML writes");
    std::fs::write(&schedule_path, hvac_assembled::one_day_schedule())
        .expect("synthetic schedule writes");
    std::fs::write(&weather_path, hvac_assembled::constant_weather(outdoor_c))
        .expect("synthetic weather writes");
    let start = hvac_assembled::fixture_start::fixture_start();
    let root = project_root();
    let dwelling = Dwelling::from_hpxml(
        &hpxml_path,
        &schedule_path,
        &weather_path,
        start,
        Duration::minutes(15),
        Duration::hours(24),
        None,
        &root.join("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("{geometry_name}: synthetic dwelling builds: {err}"));
    (dir, dwelling)
}

/// An autosized HPXML heat pump retains its recomputed duct geometry through
/// the real capacity rebuild and runs the coupled dynamic model.
#[test]
fn synthetic_hpxml_autosized_duct_geometry_reaches_dynamic_heating() {
    let geometry = DuctGeometry::first();
    let hpxml = ducted_hpxml::synthetic_hpxml(&geometry, ducted_hpxml::cold_snap_heat_pump_plant())
        .replacen("<HeatingCapacity>36000.0</HeatingCapacity>", "", 1)
        .replacen("<CoolingCapacity>36000.0</CoolingCapacity>", "", 1);
    let (_dir, mut dwelling) = synthetic_document_dwelling(geometry.name, &hpxml, -30.0);
    let autosized_capacity_w =
        hvac_assembled::parameter(dwelling.resolved_model(), "ASHP Heater", "rated_capacity_w")
            .value;
    assert!(
        autosized_capacity_w.is_finite()
            && autosized_capacity_w > 0.0
            && (autosized_capacity_w - 10_554.0).abs() > 1.0,
        "the omitted nameplate must be autosized rather than replaced by the 36000 Btu/h placeholder: {autosized_capacity_w}"
    );

    let mut dynamic_delivery_observed = false;
    for step in 0..8 {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("autosized winter step {step} fails: {err}"));
        let infiltration = telemetry(&dwelling, "ASHP Heater", tk::DUCT_INFILTRATION_W);
        if infiltration.abs() > 1e-9
            && dwelling.thermal_solver().component_gains().duct_loss_w > 1.0
        {
            dynamic_delivery_observed = true;
            break;
        }
    }
    assert!(
        dynamic_delivery_observed,
        "the autosized heat pump must report live duct infiltration and physical attic DuctLoss"
    );
}

/// A synthetic HPXML winter cold-snap through the real `Dwelling::from_hpxml`
/// entry point: the assembled ASHP with electric-resistance backup engages ER
/// on the large bare-duct geometry, routes physical DuctLoss into the attic,
/// reports live duct infiltration, and keeps the solver's standalone leakage
/// fields at zero.
#[test]
fn synthetic_hpxml_dynamic_duct_winter_heating_cold_snap_and_er_runs() {
    for geometry in DuctGeometry::all() {
        let (_dir, mut dwelling) = synthetic_geometry_dwelling(
            &geometry,
            ducted_hpxml::cold_snap_heat_pump_plant(),
            -30.0,
        );
        let config = dwelling.thermal_solver().config();
        assert_eq!(
            config.supply_duct_leakage_m3_s, 0.0,
            "{}: HPXML supply leakage must not reach the standalone solver field",
            geometry.name
        );
        assert_eq!(
            config.return_duct_leakage_m3_s, 0.0,
            "{}: HPXML return leakage must not reach the standalone solver field",
            geometry.name
        );

        let mut any_heating = false;
        let mut any_duct_loss_positive = false;
        let mut any_er = false;
        let mut any_infiltration = false;
        let mut any_duct_loss_telemetry = false;
        for step in 0..dwelling.clock.total_steps() {
            dwelling
                .step()
                .unwrap_or_else(|err| panic!("{}: winter step {step} fails: {err}", geometry.name));
            let gains = dwelling.thermal_solver().component_gains();
            if gains.hvac_heating_w > 1.0 {
                any_heating = true;
            }
            if gains.duct_loss_w > 1.0 {
                any_duct_loss_positive = true;
            }
            let er = telemetry(&dwelling, "ASHP Heater", tk::ER_CAPACITY_W);
            if er > 0.0 {
                any_er = true;
            }
            let infiltration = telemetry(&dwelling, "ASHP Heater", tk::DUCT_INFILTRATION_W);
            assert!(
                infiltration.is_finite(),
                "{}: step {step}: infiltration telemetry must be finite",
                geometry.name
            );
            if infiltration.abs() > 1e-9 {
                any_infiltration = true;
            }
            let duct_loss = telemetry(&dwelling, "ASHP Heater", tk::DUCT_LOSS_W);
            assert!(
                duct_loss.is_finite(),
                "{}: step {step}: duct loss telemetry must be finite",
                geometry.name
            );
            if duct_loss > 1e-6 {
                any_duct_loss_telemetry = true;
            }
        }
        assert!(
            any_heating,
            "{}: the winter run must deliver heating",
            geometry.name
        );
        assert!(
            any_duct_loss_positive,
            "{}: the attic must receive physical positive DuctLoss during heating",
            geometry.name
        );
        assert!(
            any_er,
            "{}: the cold snap must engage electric-resistance backup",
            geometry.name
        );
        assert!(
            any_infiltration,
            "{}: dynamic duct infiltration telemetry must be live",
            geometry.name
        );
        assert!(
            any_duct_loss_telemetry,
            "{}: dynamic duct loss telemetry must report the pre-duct loss",
            geometry.name
        );
    }
}

/// A synthetic HPXML summer run through `Dwelling::from_hpxml`: the assembled
/// two-stage heat pump cools through the dynamic ducts, stages above the low
/// stage, deposits negative physical DuctLoss in the attic, and reports live
/// duct infiltration with zero standalone solver leakage fields.
#[test]
fn synthetic_hpxml_dynamic_duct_summer_multi_stage_cooling_runs() {
    for geometry in DuctGeometry::all() {
        let (_dir, mut dwelling) =
            synthetic_geometry_dwelling(&geometry, ducted_hpxml::multi_stage_cooling_plant(), 40.0);
        let config = dwelling.thermal_solver().config();
        assert_eq!(config.supply_duct_leakage_m3_s, 0.0);
        assert_eq!(config.return_duct_leakage_m3_s, 0.0);

        let mut any_cooling = false;
        let mut any_duct_loss_negative = false;
        let mut any_multi_stage = false;
        let mut any_infiltration = false;
        for step in 0..dwelling.clock.total_steps() {
            dwelling
                .step()
                .unwrap_or_else(|err| panic!("{}: summer step {step} fails: {err}", geometry.name));
            let gains = dwelling.thermal_solver().component_gains();
            if gains.hvac_cooling_w < -1.0 {
                any_cooling = true;
            }
            if gains.duct_loss_w < -1.0 {
                any_duct_loss_negative = true;
            }
            let speed = telemetry(&dwelling, "ASHP Cooler", tk::SPEED_INDEX);
            let speed_frac = telemetry(&dwelling, "ASHP Cooler", tk::SPEED_FRAC);
            if gains.hvac_cooling_w < -1.0 && (speed >= 1.0 || speed_frac > 0.0) {
                any_multi_stage = true;
            }
            let infiltration = telemetry(&dwelling, "ASHP Cooler", tk::DUCT_INFILTRATION_W);
            assert!(infiltration.is_finite());
            if infiltration.abs() > 1e-9 {
                any_infiltration = true;
            }
            let duct_loss = telemetry(&dwelling, "ASHP Cooler", tk::DUCT_LOSS_W);
            assert!(duct_loss.is_finite());
        }
        assert!(
            any_cooling,
            "{}: the summer run must deliver cooling",
            geometry.name
        );
        assert!(
            any_duct_loss_negative,
            "{}: the attic must receive physical negative DuctLoss during cooling",
            geometry.name
        );
        assert!(
            any_multi_stage,
            "{}: the two-stage cooler must stage above the low stage",
            geometry.name
        );
        assert!(
            any_infiltration,
            "{}: dynamic duct infiltration telemetry must be live in cooling",
            geometry.name
        );
    }
}

/// Synthetic HPXML dynamic-duct dwellings checkpoint and resume bitwise on the
/// first post-restore step for both duct geometries and both seasons, with the
/// global checkpoint version unchanged.
#[test]
fn synthetic_hpxml_dynamic_duct_checkpoint_parity() {
    assert_eq!(hares_core::CHECKPOINT_VERSION, 43);
    for geometry in DuctGeometry::all() {
        for (label, plant, outdoor_c, name) in [
            (
                "winter",
                ducted_hpxml::cold_snap_heat_pump_plant(),
                -15.0,
                "ASHP Heater",
            ),
            (
                "summer",
                ducted_hpxml::multi_stage_cooling_plant(),
                40.0,
                "ASHP Cooler",
            ),
        ] {
            let (_cont_dir, mut continuous) =
                synthetic_geometry_dwelling(&geometry, plant, outdoor_c);
            let (_int_dir, mut interrupted) =
                synthetic_geometry_dwelling(&geometry, plant, outdoor_c);
            for _ in 0..2 {
                continuous.step().expect("continuous pre-checkpoint step");
                interrupted.step().expect("interrupted pre-checkpoint step");
            }
            let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
            let (_res_dir, mut resumed) = synthetic_geometry_dwelling(&geometry, plant, outdoor_c);
            resumed
                .load_checkpoint(checkpoint)
                .expect("checkpoint restores into a fresh dwelling");
            continuous.step().expect("continuous post-checkpoint step");
            resumed.step().expect("resumed post-checkpoint step");
            assert_eq!(
                dynamic_step_snapshot(&continuous, name),
                dynamic_step_snapshot(&resumed, name),
                "{} {label}: first post-restore step must match the continuous run bitwise",
                geometry.name
            );
        }
    }
}

/// A ducted electric furnace whose dynamic geometry is complete except for
/// its leakage fractions: init resolves the Tier 3 static split (no humidity
/// ports), and a live sealing update supplying both leakage fractions
/// activates the dynamic coupled model and its humidity ports.
fn add_latent_dynamic_ducted_furnace(dwelling: &mut Dwelling, name: &str, capacity_w: f64) {
    let equipment = latent_dynamic_furnace_fixture::latent_dynamic_electric_furnace(
        name,
        SERVED_ZONE,
        DUCT_ZONE,
        capacity_w,
        HEATING_SETPOINT_C,
        dwelling.latest_env(),
    );
    dwelling
        .add_equipment(equipment)
        .expect("the latent dynamic ducted electric furnace joins the roster");
}

#[test]
fn live_duct_sealing_reduces_direct_dse_losses_and_reflects_readback() {
    let mut base = ducted_host();
    add_ducted_furnace(&mut base, "Furnace", 1.0, 0.60, 50_000.0);
    let mut sealed = ducted_host();
    add_ducted_furnace(&mut sealed, "Furnace", 1.0, 0.60, 50_000.0);
    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let before = sealed
        .duct_distribution("Furnace")
        .expect("the read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(before.mode, DuctDistributionMode::Static);
    assert!((before.effective_duct_dse - 0.60).abs() < 1e-12);
    assert_eq!(before.fallback_served_fraction, None);

    let updated_dse = sealed
        .update_duct_sealing(
            "Furnace",
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.04),
                return_leakage_frac: Some(0.02),
                dse: Some(0.85),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the live sealing update applies");
    assert!((updated_dse - 0.85).abs() < 1e-12);
    let readback = sealed
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Static);
    assert!((readback.effective_duct_dse - 0.85).abs() < 1e-12);
    assert!((readback.served_fraction - 0.85).abs() < 1e-12);
    assert_eq!(readback.duct_loss_fraction, 0.0);
    assert_eq!(readback.supply_leakage_frac, 0.04);
    assert_eq!(readback.return_leakage_frac, 0.02);
    assert_eq!(readback.fallback_served_fraction, None);

    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let base_electric = electric_w(&base, "Furnace");
    let sealed_electric = electric_w(&sealed, "Furnace");
    let base_loss = telemetry(&base, "Furnace", tk::DUCT_LOSS_W);
    let sealed_loss = telemetry(&sealed, "Furnace", tk::DUCT_LOSS_W);
    assert!(
        sealed_electric < base_electric,
        "sealing a direct-DSE unit must reduce gross output for the same served load: \
         sealed={sealed_electric} W, base={base_electric} W"
    );
    assert!(
        sealed_loss < base_loss,
        "sealing a direct-DSE unit must reduce the discarded duct share: \
         sealed={sealed_loss} W, base={base_loss} W"
    );
}

#[test]
fn live_duct_sealing_reduces_static_ashrae_losses_and_reflects_readback() {
    let mut base = ducted_host();
    add_already_modeled_ducted_furnace(&mut base, "Furnace", 50_000.0);
    let mut sealed = ducted_host();
    add_already_modeled_ducted_furnace(&mut sealed, "Furnace", 50_000.0);
    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let before = sealed
        .duct_distribution("Furnace")
        .expect("the read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(before.mode, DuctDistributionMode::Static);
    assert!(before.served_fraction > 0.0 && before.served_fraction < 1.0);
    assert!(before.duct_loss_fraction > 0.0);

    let dse = sealed
        .update_duct_sealing(
            "Furnace",
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.02),
                return_leakage_frac: Some(0.01),
                supply_r_m2_k_w: Some(3.0),
                return_r_m2_k_w: Some(3.0),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the live sealing update applies");
    let readback = sealed
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Static);
    assert!((readback.effective_duct_dse - dse).abs() < 1e-12);
    assert!((readback.effective_duct_dse - readback.served_fraction).abs() < 1e-12);
    assert!(
        readback.served_fraction > before.served_fraction,
        "sealing must raise the static ASHRAE served fraction"
    );
    assert_eq!(readback.supply_leakage_frac, 0.02);
    assert_eq!(readback.return_leakage_frac, 0.01);
    assert_eq!(readback.supply_r_m2_k_w, 3.0);
    assert_eq!(readback.return_r_m2_k_w, 3.0);
    assert_eq!(readback.fallback_served_fraction, None);

    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let base_loss = base.thermal_solver().component_gains().duct_loss_w.abs();
    let sealed_loss = sealed.thermal_solver().component_gains().duct_loss_w.abs();
    assert!(
        sealed_loss < base_loss,
        "sealing a static ASHRAE unit must reduce the duct-zone loss: \
         sealed={sealed_loss} W, base={base_loss} W"
    );
}

#[test]
fn live_duct_sealing_reduces_dynamic_duct_losses_and_updates_ua_from_resistance() {
    let mut base = ducted_host();
    add_dynamic_ducted_furnace(&mut base, "Furnace", 50_000.0);
    let mut sealed = ducted_host();
    add_dynamic_ducted_furnace(&mut sealed, "Furnace", 50_000.0);
    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let before = sealed
        .duct_distribution("Furnace")
        .expect("the read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(before.mode, DuctDistributionMode::Dynamic);
    assert_eq!(before.effective_duct_dse, 1.0);
    assert!(before.fallback_served_fraction.is_some());
    assert_eq!(before.supply_ua_w_k, 30.0);

    let dse = sealed
        .update_duct_sealing(
            "Furnace",
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.02),
                return_leakage_frac: Some(0.01),
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the live sealing update applies");
    assert_eq!(dse, 1.0);
    let readback = sealed
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Dynamic);
    assert_eq!(readback.effective_duct_dse, 1.0);
    assert_eq!(readback.served_fraction, 1.0);
    assert_eq!(readback.duct_loss_fraction, 0.0);
    assert_eq!(readback.supply_leakage_frac, 0.02);
    assert_eq!(readback.return_leakage_frac, 0.01);
    assert_eq!(readback.supply_r_m2_k_w, 4.0);
    assert_eq!(readback.return_r_m2_k_w, 2.0);
    assert!(
        (readback.supply_ua_w_k - 5.0).abs() < 1e-12,
        "supply UA must drop from 30 W/K to area/R = 5 W/K, got {}",
        readback.supply_ua_w_k
    );
    assert!(
        (readback.return_ua_w_k - 5.0).abs() < 1e-12,
        "return UA must drop from 12 W/K to area/R = 5 W/K, got {}",
        readback.return_ua_w_k
    );
    assert!(readback.fallback_served_fraction.is_some());

    base.step().expect("the base dwelling steps");
    sealed.step().expect("the sealed dwelling steps");
    let base_loss = base.thermal_solver().component_gains().duct_loss_w.abs();
    let sealed_loss = sealed.thermal_solver().component_gains().duct_loss_w.abs();
    let base_infiltration = telemetry(&base, "Furnace", tk::DUCT_INFILTRATION_W).abs();
    let sealed_infiltration = telemetry(&sealed, "Furnace", tk::DUCT_INFILTRATION_W).abs();
    assert!(
        sealed_loss < base_loss,
        "sealing a dynamic-duct unit must reduce the duct-zone loss: \
         sealed={sealed_loss} W, base={base_loss} W"
    );
    assert!(
        sealed_infiltration < base_infiltration,
        "sealing a dynamic-duct unit must reduce duct leakage infiltration: \
         sealed={sealed_infiltration} W, base={base_infiltration} W"
    );
}

/// A two-zone synthetic host whose removable heating plant is ductless: the
/// latent dynamic furnace added by the sealing tests is then the first ducted
/// unit and starts with no retained duct-zone humidity port.
fn heating_only_synthetic_host() -> (tempfile::TempDir, Dwelling) {
    let geometry = DuctGeometry::first();
    let plant = r#"<HVACPlant>
      <PrimarySystems>
        <PrimaryHeatingSystem idref="HeatingSystem1"/>
      </PrimarySystems>
      <HeatingSystem>
        <SystemIdentifier id="HeatingSystem1"/>
        <HeatingSystemType><ElectricResistance/></HeatingSystemType>
        <HeatingSystemFuel>electricity</HeatingSystemFuel>
        <HeatingCapacity>36000.0</HeatingCapacity>
        <AnnualHeatingEfficiency>
          <Units>Percent</Units>
          <Value>1.0</Value>
        </AnnualHeatingEfficiency>
        <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
      </HeatingSystem>
    </HVACPlant>"#;
    let hpxml = geometry.building_hpxml(&ducted_hpxml::hvac_body(plant, ""));
    let (dir, mut dwelling) = synthetic_document_dwelling(geometry.name, &hpxml, 0.0);
    dwelling
        .remove_equipment_by_end_use(&[EndUse::HVAC_HEATING, EndUse::HVAC_COOLING])
        .expect("the synthetic heating plant leaves the roster");
    (dir, dwelling)
}

#[test]
fn live_duct_sealing_activates_dynamic_humidity_ports_monotonically() {
    let (_dir, mut dwelling) = heating_only_synthetic_host();
    add_latent_dynamic_ducted_furnace(&mut dwelling, "Furnace", 50_000.0);
    let before = dwelling
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(before.mode, DuctDistributionMode::Static);
    assert!(
        !dwelling.ports.humidity.iter().any(|h| h.zone == DUCT_ZONE),
        "the static split declares no duct-zone humidity slot"
    );
    let thermal_before: Vec<_> = dwelling.ports.thermal.iter().map(|t| t.zone).collect();

    let dse = dwelling
        .update_duct_sealing(
            "Furnace",
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.05),
                return_leakage_frac: Some(0.03),
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("leakage and insulation updates activate the dynamic model");
    assert_eq!(dse, 1.0);
    let readback = dwelling
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Dynamic);
    assert!(readback.fallback_served_fraction.is_some());
    assert_eq!(readback.supply_r_m2_k_w, 4.0);
    assert_eq!(readback.return_r_m2_k_w, 2.0);
    assert_eq!(
        readback.supply_ua_w_k, 5.0,
        "activating dynamic ducts and adding insulation in one update must \
         recompute supply UA from the new R-value"
    );
    assert_eq!(
        readback.return_ua_w_k, 5.0,
        "activating dynamic ducts and adding insulation in one update must \
         recompute return UA from the new R-value"
    );

    for zone in [SERVED_ZONE, DUCT_ZONE] {
        assert!(
            dwelling.ports.humidity.iter().any(|h| h.zone == zone),
            "the dynamic model must declare a humidity slot for {zone:?}"
        );
        assert!(
            dwelling.ports.thermal.iter().any(|t| t.zone == zone),
            "the dynamic model must declare a thermal slot for {zone:?}"
        );
    }
    let thermal_after: Vec<_> = dwelling.ports.thermal.iter().map(|t| t.zone).collect();
    assert_eq!(
        &thermal_after[..thermal_before.len()],
        thermal_before.as_slice(),
        "existing thermal slots keep their order and values"
    );
}

#[test]
fn live_duct_sealing_activated_dynamic_ports_rebuild_after_checkpoint_restore() {
    let (_source_dir, mut source) = heating_only_synthetic_host();
    add_latent_dynamic_ducted_furnace(&mut source, "Furnace", 50_000.0);
    source.step().expect("the source pre-seal step");
    source
        .update_duct_sealing(
            "Furnace",
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.05),
                return_leakage_frac: Some(0.03),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the source activates the dynamic model");
    for zone in [SERVED_ZONE, DUCT_ZONE] {
        assert!(source.ports.humidity.iter().any(|h| h.zone == zone));
    }
    let readback = source
        .duct_distribution("Furnace")
        .expect("read-back succeeds")
        .expect("the furnace carries a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Dynamic);
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");

    let (_target_dir, mut restored) = heating_only_synthetic_host();
    add_latent_dynamic_ducted_furnace(&mut restored, "Furnace", 50_000.0);
    assert!(
        !restored.ports.humidity.iter().any(|h| h.zone == DUCT_ZONE),
        "the target starts without the dynamic humidity slots"
    );
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores into the fresh latent-dynamic dwelling");
    for zone in [SERVED_ZONE, DUCT_ZONE] {
        assert!(
            restored.ports.humidity.iter().any(|h| h.zone == zone),
            "the restore must rebuild the humidity slot for {zone:?}"
        );
    }
    assert_eq!(
        restored
            .duct_distribution("Furnace")
            .expect("read-back succeeds"),
        Some(readback)
    );
    source.step().expect("continuous post-restore step");
    restored.step().expect("resumed post-restore step");
    assert_eq!(
        dynamic_step_snapshot(&source, "Furnace"),
        dynamic_step_snapshot(&restored, "Furnace"),
        "post-restore dynamic duct stepping must match the continuous run bitwise"
    );
}

#[test]
fn live_duct_sealed_checkpoint_resumes_bit_identically_across_tiers() {
    for (label, add) in [
        (
            "direct",
            (|d: &mut Dwelling| add_ducted_furnace(d, "Furnace", 1.0, 0.60, 50_000.0))
                as fn(&mut Dwelling),
        ),
        (
            "static",
            (|d: &mut Dwelling| add_already_modeled_ducted_furnace(d, "Furnace", 50_000.0))
                as fn(&mut Dwelling),
        ),
        (
            "dynamic",
            (|d: &mut Dwelling| add_dynamic_ducted_furnace(d, "Furnace", 50_000.0))
                as fn(&mut Dwelling),
        ),
    ] {
        let update = match label {
            "direct" => DuctSealingUpdate {
                dse: Some(0.85),
                ..DuctSealingUpdate::default()
            },
            "static" => DuctSealingUpdate {
                supply_leakage_frac: Some(0.02),
                return_leakage_frac: Some(0.01),
                supply_r_m2_k_w: Some(3.0),
                return_r_m2_k_w: Some(3.0),
                ..DuctSealingUpdate::default()
            },
            _ => DuctSealingUpdate {
                supply_leakage_frac: Some(0.02),
                return_leakage_frac: Some(0.01),
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..DuctSealingUpdate::default()
            },
        };
        let mut continuous = ducted_host();
        add(&mut continuous);
        continuous.step().expect("continuous pre-seal step");
        continuous
            .update_duct_sealing("Furnace", update)
            .expect("the continuous run seals");
        let readback = continuous
            .duct_distribution("Furnace")
            .expect("read-back succeeds")
            .expect("the furnace carries a duct distribution");

        let mut interrupted = ducted_host();
        add(&mut interrupted);
        interrupted.step().expect("interrupted pre-seal step");
        interrupted
            .update_duct_sealing("Furnace", update)
            .expect("the interrupted run seals");
        let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
        let mut resumed = ducted_host();
        add(&mut resumed);
        resumed
            .load_checkpoint(checkpoint)
            .expect("checkpoint restores into a fresh dwelling");
        assert_eq!(
            resumed
                .duct_distribution("Furnace")
                .expect("read-back succeeds"),
            Some(readback),
            "{label}: restored duct state must match the sealed source exactly"
        );

        continuous.step().expect("continuous post-restore step");
        resumed.step().expect("resumed post-restore step");
        assert_eq!(
            dynamic_step_snapshot(&continuous, "Furnace"),
            dynamic_step_snapshot(&resumed, "Furnace"),
            "{label}: post-restore stepping must match the continuous sealed run bitwise"
        );
    }
}

/// A 60 s dynamic-ducted heat pump delivers a positive solver request through
/// the duct model, holds off a wrong-sign request, and holds off a positive
/// request zeroed by a zero load fraction, with the duct loss following each
/// committed delivery.
#[test]
fn dynamic_ducted_heat_pump_holds_positive_zero_and_wrong_sign_requests_at_60s() {
    for geometry in DuctGeometry::all() {
        let hpxml =
            ducted_hpxml::synthetic_hpxml(&geometry, ducted_hpxml::cold_snap_heat_pump_plant());
        let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
            &hpxml,
            -15.0,
            serde_json::json!({"ASHP Heater": {"backup_capacity_w": 0.0}}),
            Duration::seconds(60),
        );
        let name = "ASHP Heater";
        dwelling.apply_control(
            name,
            hares_types::ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(30.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
        );
        let mut active_steps = 0usize;
        let mut dynamic_steps = 0usize;
        for step_index in 0..8 {
            let step = dwelling
                .step()
                .unwrap_or_else(|err| panic!("{} step {step_index}: {err}", geometry.name));
            if step.hvac_heating_w > 1e-6 {
                active_steps += 1;
            }
            if telemetry(&dwelling, name, tk::DUCT_LOSS_W).abs() > 1e-9 {
                dynamic_steps += 1;
            }
        }
        assert!(
            active_steps > 0,
            "{}: the 60 s positive request must deliver heat",
            geometry.name
        );
        assert!(
            dynamic_steps > 0,
            "{}: the 60 s delivery must run the dynamic duct model",
            geometry.name
        );

        dwelling.apply_control(
            name,
            hares_types::ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(-50.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
        );
        let wrong_sign = dwelling
            .step()
            .unwrap_or_else(|err| panic!("{} wrong-sign step: {err}", geometry.name));
        assert_eq!(
            wrong_sign.hvac_heating_w, 0.0,
            "{}: a wrong-sign 60 s request must deliver no heat",
            geometry.name
        );
        assert!(
            telemetry(&dwelling, name, tk::DUCT_LOSS_W).abs() <= 1e-9,
            "{}: a held-off request must carry no duct loss",
            geometry.name
        );

        dwelling.apply_control(
            name,
            hares_types::ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(30.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
        );
        let positive = dwelling
            .step()
            .unwrap_or_else(|err| panic!("{} restored positive step: {err}", geometry.name));
        assert!(
            positive.hvac_heating_w > 1e-6,
            "{}: the restored positive 60 s request must deliver heat",
            geometry.name
        );

        dwelling.apply_control(
            name,
            hares_types::ControlSignal::LoadFraction { fraction: 0.0 },
        );
        let zeroed = dwelling
            .step()
            .unwrap_or_else(|err| panic!("{} zero-load-fraction step: {err}", geometry.name));
        assert_eq!(
            zeroed.hvac_heating_w, 0.0,
            "{}: a zero load fraction must hold the 60 s request off",
            geometry.name
        );
        assert!(
            telemetry(&dwelling, name, tk::DUCT_LOSS_W).abs() <= 1e-9,
            "{}: a zeroed request must carry no duct loss",
            geometry.name
        );

        dwelling.apply_control(
            name,
            hares_types::ControlSignal::LoadFraction { fraction: 1.0 },
        );
        let restored = dwelling
            .step()
            .unwrap_or_else(|err| panic!("{} restored load-fraction step: {err}", geometry.name));
        assert!(
            restored.hvac_heating_w > 1e-6,
            "{}: releasing the zero load fraction must restore 60 s delivery",
            geometry.name
        );
    }
}
