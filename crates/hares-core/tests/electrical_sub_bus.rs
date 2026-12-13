//! Integration tests for electrical sub-buses: a dwelling whose loads and
//! sources are wired to non-main `BusId`s behind an inline source (a UPS or
//! portable power station).
//!
//! The tests drive the real `Dwelling` assembly and stepping: a multi-bus
//! dwelling accounts for every bus in its premise totals, a utility outage
//! drops the unbacked main bus while a backed sub-bus keeps serving its
//! load, the island imbalance is summed per live component so a dead bus
//! never contaminates a live one and disjoint islands never cancel, and the
//! roster-frozen topology fails closed on a shape the model cannot
//! represent.

use std::collections::HashMap;

use arrow::array::{Array, Float64Array};
use arrow::record_batch::RecordBatch;
use common::write_synthetic_dwelling_toml;
use hares_core::Dwelling;
use hares_equipment::battery::Battery;
use hares_equipment::config::ConfigValue;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
use hares_types::telemetry_keys as tk;
use hares_types::{
    Aggregation, BusId, ControlSignal, EndUse, IslandTransfer, Sampling, Unit, VariableKind,
};

mod common;

/// A constant-power scheduled load of `watts` on `bus`.
fn add_load(dwelling: &mut Dwelling, name: &str, watts: f64, bus: BusId) {
    common::add_scheduled_load(dwelling, name, watts, bus, "ScheduledLoad");
}

/// A constant-power scheduled load with an optional reactive ZIP model.
fn add_load_with_zip(
    dwelling: &mut Dwelling,
    name: &str,
    watts: f64,
    bus: BusId,
    zip: Option<hares_physics::zip::ZipLoad>,
) {
    common::add_scheduled_load_with_zip(dwelling, name, watts, bus, "ScheduledLoad", zip);
}

/// A dwelling with no equipment, ready for the caller's roster.
fn empty_dwelling(tag: &str) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_synthetic_dwelling_toml(&toml_path, 9411, 1800, None);
    Dwelling::from_toml_config(&toml_path).expect("build dwelling")
}

/// A dwelling with no equipment and one verbosity-`verbosity` `Memory`
/// report, ready for the caller's roster: the recorded rows let a test
/// assert the output columns' values beside the telemetry.
fn empty_dwelling_with_report(tag: &str, verbosity: u8) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_synthetic_dwelling_toml(&toml_path, 9411, 1800, Some(verbosity));
    Dwelling::from_toml_config(&toml_path).expect("build dwelling")
}

/// A battery on `bus` with the given discharge limit and `backed_buses`
/// scope, at `initial_soc`.
fn add_battery(
    dwelling: &mut Dwelling,
    name: &str,
    bus: BusId,
    backed_buses: Option<Vec<BusId>>,
    max_discharge_w: f64,
    initial_soc: f64,
    bms_mode: Option<&str>,
) {
    add_battery_with_island_transfer(
        dwelling,
        name,
        bus,
        backed_buses,
        max_discharge_w,
        initial_soc,
        bms_mode,
        IslandTransfer::StepLag,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "the test helper exposes each independent battery placement and transfer input"
)]
fn add_battery_with_island_transfer(
    dwelling: &mut Dwelling,
    name: &str,
    bus: BusId,
    backed_buses: Option<Vec<BusId>>,
    max_discharge_w: f64,
    initial_soc: f64,
    bms_mode: Option<&str>,
    island_transfer: IslandTransfer,
) {
    let mut cfg = battery_config(backed_buses, max_discharge_w, initial_soc, bms_mode);
    cfg.island_transfer = island_transfer;
    let mut config =
        EquipmentConfig::from_typed(name.to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = bus;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add_equipment must succeed");
}

/// An inline bypass UPS on `bus` backing `backed_buses`, with the given
/// pass-through rating and optional charge cap, at `initial_soc`.
fn add_bypass_battery(
    dwelling: &mut Dwelling,
    name: &str,
    bus: BusId,
    backed_buses: Vec<BusId>,
    initial_soc: f64,
    pass_through_limit_w: Option<f64>,
    bypass_charge_limit_w: Option<f64>,
) {
    add_bypass_battery_with_island_transfer(
        dwelling,
        name,
        bus,
        backed_buses,
        initial_soc,
        pass_through_limit_w,
        bypass_charge_limit_w,
        None,
        IslandTransfer::StepLag,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "the test helper exposes each independent bypass placement and transfer input"
)]
fn add_bypass_battery_with_island_transfer(
    dwelling: &mut Dwelling,
    name: &str,
    bus: BusId,
    backed_buses: Vec<BusId>,
    initial_soc: f64,
    pass_through_limit_w: Option<f64>,
    bypass_charge_limit_w: Option<f64>,
    bypass_efficiency: Option<f64>,
    island_transfer: IslandTransfer,
) {
    let mut cfg = battery_config(Some(backed_buses), 5000.0, initial_soc, None);
    cfg.bypass_mode = true;
    cfg.pass_through_limit_w = pass_through_limit_w;
    cfg.bypass_charge_limit_w = bypass_charge_limit_w;
    cfg.bypass_efficiency = bypass_efficiency;
    cfg.island_transfer = island_transfer;
    let mut config =
        EquipmentConfig::from_typed(name.to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = bus;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass Battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add_equipment must succeed");
}

/// The standard downstream UPS used by the upstream-headroom cases.
fn add_inline_recharge_ups(dwelling: &mut Dwelling) {
    add_bypass_battery(
        dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.4,
        None,
        Some(1000.0),
    );
}

/// Transition from utility service to a formed upstream island.
fn form_upstream_island(dwelling: &mut Dwelling) {
    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("upstream island");
}

/// An equipment's grid-facing active power, positive when consuming.
fn equipment_active_power_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .and_then(|eq| eq.telemetry().get("active_power_kw"))
        .unwrap_or_else(|| panic!("active power for {name}"))
}

/// The downstream UPS uses exactly the expected input power without
/// shedding any load from the upstream island.
fn assert_inline_input_power_and_balance(dwelling: &Dwelling, expected_w: f64) {
    let ups_w = equipment_active_power_w(dwelling, "InlineUps");
    assert!(
        (ups_w - expected_w).abs() < 1.0,
        "expected {expected_w} W of upstream-limited input power, got {ups_w} W"
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the bounded recharge must not shed island load, got {} W unserved",
        telem.island_unserved_w
    );
}

/// A real standalone PV array on MAIN, initialized with its irradiance
/// surface present before the roster registers it.
fn add_main_pv(dwelling: &mut Dwelling, name: &str, capacity_w: f64) {
    let typed: hares_equipment::PvConfig = serde_json::from_value(serde_json::json!({
        "capacity_w": capacity_w,
        "tilt_deg": 30.0,
        "azimuth_deg": 180.0
    }))
    .expect("PV config");
    let config = EquipmentConfig::from_typed(name.to_string(), "PV".to_string(), typed)
        .expect("typed PV config");
    let surface_id = config
        .require_typed::<hares_equipment::PvConfig>("PV")
        .expect("read PV config")
        .array_orientations(name)
        .expect("PV orientation")[0]
        .surface_id;
    let mut env = dwelling.latest_env().clone();
    env.weather
        .solar_irradiance
        .push(hares_types::SurfaceIrradiance {
            surface_id,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        });
    let mut pv = hares_equipment::pv::PV::new(config.clone());
    pv.init(&config, &env).expect("init PV");
    dwelling.add_equipment(Box::new(pv)).expect("add PV");
}

/// A real DC-coupled hybrid on MAIN with a declared PV array.
fn add_main_hybrid(dwelling: &mut Dwelling, name: &str, capacity_w: f64, inverter_ac_limit_w: f64) {
    add_main_hybrid_with_island_transfer(
        dwelling,
        name,
        capacity_w,
        inverter_ac_limit_w,
        IslandTransfer::StepLag,
    );
}

fn add_main_hybrid_with_island_transfer(
    dwelling: &mut Dwelling,
    name: &str,
    capacity_w: f64,
    inverter_ac_limit_w: f64,
    island_transfer: IslandTransfer,
) {
    let mut cfg = battery_config(Some(vec![BusId::MAIN]), 5000.0, 0.95, None);
    cfg.island_transfer = island_transfer;
    cfg.dc_pv = Some(
        serde_json::from_value(serde_json::json!({
            "capacity_w": capacity_w,
            "tilt_deg": 30.0,
            "azimuth_deg": 180.0
        }))
        .expect("DC PV config"),
    );
    cfg.inverter_ac_limit_w = Some(inverter_ac_limit_w);
    let orientations = cfg
        .dc_pv
        .as_ref()
        .expect("hybrid array")
        .as_harvest_spec()
        .irradiance_orientations(name)
        .expect("hybrid orientations");
    let config = EquipmentConfig::from_typed(name.to_string(), "Battery".to_string(), cfg).unwrap();
    let mut env = dwelling.latest_env().clone();
    for orientation in orientations {
        env.weather
            .solar_irradiance
            .push(hares_types::SurfaceIrradiance {
                surface_id: orientation.surface_id,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            });
    }
    let mut hybrid = Battery::new(config.clone());
    hybrid.init(&config, &env).expect("init hybrid");
    dwelling
        .add_equipment(Box::new(hybrid))
        .expect("add hybrid");
}

/// An inline bypass hybrid UPS on `input_bus` backing `backed_buses`, with
/// a declared DC-coupled PV array and an immediate island transfer.
fn add_bypass_hybrid(
    dwelling: &mut Dwelling,
    name: &str,
    input_bus: BusId,
    backed_buses: Vec<BusId>,
    capacity_w: f64,
    inverter_ac_limit_w: f64,
    island_transfer: IslandTransfer,
) {
    let mut cfg = battery_config(Some(backed_buses), 5000.0, 0.5, None);
    cfg.bypass_mode = true;
    cfg.standby_power_w = Some(0.0);
    cfg.island_transfer = island_transfer;
    cfg.dc_pv = Some(
        serde_json::from_value(serde_json::json!({
            "capacity_w": capacity_w,
            "tilt_deg": 30.0,
            "azimuth_deg": 180.0
        }))
        .expect("DC PV config"),
    );
    cfg.inverter_ac_limit_w = Some(inverter_ac_limit_w);
    let orientations = cfg
        .dc_pv
        .as_ref()
        .expect("hybrid array")
        .as_harvest_spec()
        .irradiance_orientations(name)
        .expect("hybrid orientations");
    let mut config =
        EquipmentConfig::from_typed(name.to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = input_bus;
    let mut env = dwelling.latest_env().clone();
    for orientation in orientations {
        env.weather
            .solar_irradiance
            .push(hares_types::SurfaceIrradiance {
                surface_id: orientation.surface_id,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            });
    }
    let mut hybrid = Battery::new(config.clone());
    hybrid.init(&config, &env).expect("init bypass hybrid");
    dwelling
        .add_equipment(Box::new(hybrid))
        .expect("add bypass hybrid");
}

/// Give every registered envelope and equipment surface a 1000 W/m2 direct
/// irradiance row, repeated every step.
fn set_full_sun(dwelling: &mut Dwelling) {
    let row: Vec<_> = dwelling
        .environment
        .surface_geometry()
        .iter()
        .map(|surface| hares_types::SurfaceIrradiance {
            surface_id: surface.surface_id,
            direct_w_m2: 1000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        })
        .collect();
    dwelling
        .environment
        .set_solar_override(vec![row])
        .expect("full-sun override");
}

/// The test battery config, with only the scenario-relevant fields varied.
fn battery_config(
    backed_buses: Option<Vec<BusId>>,
    max_discharge_w: f64,
    initial_soc: f64,
    bms_mode: Option<&str>,
) -> BatteryConfig {
    BatteryConfig {
        backed_buses,
        max_discharge_w,
        initial_soc: Some(initial_soc),
        bms_mode: bms_mode.map(str::to_string),
        ..common::default_test_battery_config()
    }
}

/// A caller-supplied automatic controller for `battery_name`.
fn automatic_bms(battery_name: &str) -> hares_core::actors::BatteryManagementActor {
    hares_core::actors::BatteryManagementActor::new(
        battery_name,
        hares_core::actors::BmsParams {
            bms_mode: hares_types::BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.9,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            grid_export_rule: hares_types::GridExportRule::Unrestricted,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            price_schedule: None,
            steps_per_day: 96,
            min_dwell_steps: 0,
        },
    )
}

/// The dwelling's per-bus telemetry entry for `bus`, if present.
fn bus_entry(dwelling: &Dwelling, bus: BusId) -> hares_core::telemetry::BusTelemetry {
    dwelling
        .telemetry()
        .expect("telemetry")
        .bus_telemetry
        .into_iter()
        .find(|entry| entry.bus_id == bus)
        .unwrap_or_else(|| panic!("no telemetry entry for {bus}"))
}

/// The summed scheduled-load power the equipment actually delivered this
/// step (W), read through the public telemetry surface.
fn delivered_load_w(dwelling: &Dwelling, name: &str) -> f64 {
    let telemetry = dwelling.telemetry().expect("telemetry");
    let idx = telemetry
        .equipment_names
        .iter()
        .position(|n| n == name)
        .unwrap_or_else(|| panic!("equipment '{name}' not found"));
    telemetry.equipment_power_w[idx]
}

/// Reads a named `Float64` value column from a concatenated report batch,
/// one value per recorded row.
fn recorded_column(batch: &RecordBatch, name: &str) -> Vec<f64> {
    let idx = batch
        .schema()
        .fields()
        .iter()
        .position(|field| field.name() == name)
        .unwrap_or_else(|| panic!("report schema lacks column '{name}'"));
    let array = batch
        .column(idx)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("the value column is f64");
    (0..array.len()).map(|row| array.value(row)).collect()
}

/// The catalogue's conditional electrical columns follow the topology: a
/// multi-bus dwelling emits the per-bus and per-island-component columns,
/// an `Immediate` single-bus dwelling emits its main bus's switchover
/// column, and a legacy single-bus `StepLag` dwelling emits none.
#[test]
fn conditional_bus_columns_follow_the_topology() {
    use hares_output::build_schema;

    let column_names = |dwelling: &Dwelling| -> Vec<String> {
        build_schema(&dwelling.catalogue(), 0, false)
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    };

    let mut multi = empty_dwelling("multi-bus-catalogue");
    add_load(&mut multi, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut multi,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );
    let names = column_names(&multi);
    let catalogue = multi.catalogue();
    let switchover = catalogue
        .resolve("Bus 1 Switchover Unserved Energy (J)")
        .expect("the sub-bus switchover variable is declared");
    assert_eq!(switchover.unit, Unit::Joule);
    assert_eq!(switchover.kind, VariableKind::Energy);
    assert_eq!(switchover.aggregation, Aggregation::Sum);
    assert_eq!(switchover.sampling, Sampling::IntervalTotal);
    for expected in [
        "Bus 0 Net Active Power (kW)",
        "Bus 0 Net Reactive Power (kVAR)",
        "Bus 0 Voltage (pu)",
        "Bus 0 Energized (bool)",
        "Bus 0 Switchover Unserved Energy (J)",
        "Bus 1 Net Active Power (kW)",
        "Bus 1 Switchover Unserved Energy (J)",
        "Island Component 0 Unserved Power (W)",
        "Island Component 1 Unserved Power (W)",
        "Island Component 1 Excess Power (W)",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "multi-bus schema lacks '{expected}': {names:?}"
        );
    }

    let mut immediate = empty_dwelling("immediate-catalogue");
    add_load(&mut immediate, "MainLoad", 1000.0, BusId::MAIN);
    add_battery_with_island_transfer(
        &mut immediate,
        "MainBattery",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );
    let names = column_names(&immediate);
    assert!(
        names
            .iter()
            .any(|name| name == "Bus 0 Switchover Unserved Energy (J)"),
        "an Immediate single-bus dwelling emits its main bus's switchover column: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Island Component ")),
        "a single-component dwelling must not duplicate its aggregate imbalance: {names:?}"
    );

    let mut legacy = empty_dwelling("legacy-catalogue");
    add_load(&mut legacy, "MainLoad", 1000.0, BusId::MAIN);
    let names = column_names(&legacy);
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Bus ") || name.starts_with("Island Component ")),
        "a legacy single-bus StepLag catalogue must emit no bus columns: {names:?}"
    );

    // A whole-home source backing every bus with an unbacked sub-bus load is
    // a single component: the sub-bus follows MAIN, so no per-component
    // column is emitted.
    let mut single_component = empty_dwelling("single-component-catalogue");
    add_load(&mut single_component, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut single_component,
        "MainBattery",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
    );
    let names = column_names(&single_component);
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Island Component ")),
        "a whole-home source with an unbacked sub-bus load forms one component, so no \
         per-component column is emitted: {names:?}"
    );

    // A whole-home source plus an inline bypass UPS can separate onto its own
    // island when the whole-home source depletes, so the dwelling has two
    // canonical components (MAIN and the UPS output bus) and emits both sets
    // of per-component columns.
    let mut whole_home = empty_dwelling("whole-home-catalogue");
    add_load(&mut whole_home, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut whole_home,
        "MainBattery",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut whole_home,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        None,
        None,
    );
    let names = column_names(&whole_home);
    for expected in [
        "Island Component 0 Unserved Power (W)",
        "Island Component 0 Excess Power (W)",
        "Island Component 1 Unserved Power (W)",
        "Island Component 1 Excess Power (W)",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "a whole-home source plus inline bypass UPS emits both component columns, missing \
             '{expected}': {names:?}"
        );
    }
}

/// The conditional per-bus and per-component output columns record the
/// solver's per-bus state and the step's component imbalance: the values
/// match the telemetry, the aggregate imbalance is the sum of the
/// components (never double-summed), and a dead main bus records zero
/// while the live sub-bus records its own net.
#[test]
fn multi_bus_recording_writes_the_per_bus_and_component_columns() {
    let mut dwelling = empty_dwelling_with_report("multi-bus-record", 0);
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load_with_zip(
        &mut dwelling,
        "SubLoad",
        1000.0,
        BusId(1),
        Some(hares_physics::zip::ZipLoad::reactive_only(
            0.0, 0.0, 1.0, 0.8,
        )),
    );
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        500.0,
        0.6,
        None,
    );

    dwelling.step().expect("utility-up step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");
    let island = dwelling.telemetry().expect("telemetry");
    let result = dwelling.finish().expect("finish");
    let batches = result.reports[0].batches();
    let batch = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");

    let bus0_net = recorded_column(&batch, "Bus 0 Net Active Power (kW)");
    let bus1_net = recorded_column(&batch, "Bus 1 Net Active Power (kW)");
    let bus1_reactive = recorded_column(&batch, "Bus 1 Net Reactive Power (kVAR)");
    let bus0_energized = recorded_column(&batch, "Bus 0 Energized (bool)");
    let bus1_energized = recorded_column(&batch, "Bus 1 Energized (bool)");
    assert_eq!(
        bus0_energized[0], 1.0,
        "both buses are energized at utility up"
    );
    assert_eq!(
        bus1_energized[0], 1.0,
        "both buses are energized at utility up"
    );
    assert!(
        (bus0_net[0] - 1.0).abs() < 1e-9,
        "the main bus records its 1000 W load: {}",
        bus0_net[0]
    );
    // The unmanaged inline battery self-consumes its 500 W discharge limit
    // at utility up, so the sub-bus net is its 1000 W load less that 500 W.
    assert!(
        (bus1_net[0] - 0.5).abs() < 1e-9,
        "the sub bus records its load less the self-consumption discharge: {}",
        bus1_net[0]
    );
    assert!(
        (bus1_reactive[0] - 0.75).abs() < 1e-9,
        "1000 W at 0.8 power factor records 750 var as 0.75 kVAR: {}",
        bus1_reactive[0]
    );

    assert_eq!(
        bus0_energized[2], 0.0,
        "the dead main bus records not-energized"
    );
    assert!(
        bus0_net[2].abs() < 1e-9,
        "the dead main bus records zero net: {}",
        bus0_net[2]
    );
    assert_eq!(
        bus1_energized[2], 1.0,
        "the backed sub-bus records energized"
    );
    assert!(
        (bus1_net[2] - 0.5).abs() < 1e-9,
        "the sub-bus net is its load less the battery discharge: {}",
        bus1_net[2]
    );

    let component0 = recorded_column(&batch, "Island Component 0 Unserved Power (W)");
    let component1 = recorded_column(&batch, "Island Component 1 Unserved Power (W)");
    assert!(
        component0[2].abs() < 1e-9,
        "the dead main component records no imbalance: {}",
        component0[2]
    );
    assert!(
        (component1[2] - 500.0).abs() < 1e-9,
        "the live sub component records its 500 W shortfall: {}",
        component1[2]
    );
    assert!(
        (component0[2] + component1[2] - island.island_unserved_w).abs() < 1e-9,
        "the components sum to the aggregate imbalance, never double-counted"
    );
}

/// An immediate transfer records the served net power, energized voltage,
/// and transition-step unserved energy on its bus. The following formed
/// island step returns the energy column to zero rather than carrying the
/// transition's value forward.
#[test]
fn immediate_transfer_recording_writes_net_power_voltage_and_unserved_energy() {
    let mut dwelling = empty_dwelling_with_report("immediate-record", 0);
    add_load(&mut dwelling, "MainLoad", 1500.0, BusId::MAIN);
    add_battery_with_island_transfer(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        None,
        500.0,
        0.6,
        None,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );

    dwelling.step().expect("utility-up step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("immediate transfer step");
    dwelling.step().expect("formed island step");
    let result = dwelling.finish().expect("finish");
    let batches = result.reports[0].batches();
    let batch = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");

    let net = recorded_column(&batch, "Bus 0 Net Active Power (kW)");
    let voltage = recorded_column(&batch, "Bus 0 Voltage (pu)");
    let energized = recorded_column(&batch, "Bus 0 Energized (bool)");
    let unserved = recorded_column(&batch, "Bus 0 Switchover Unserved Energy (J)");
    let expected_transition_net_kw = (1499.5 - 500.0 * (1.0 - 20.0 / 60_000.0)) / 1000.0;
    assert!(
        (net[1] - expected_transition_net_kw).abs() < 1e-9,
        "the transition row records served load less served battery output: {}",
        net[1]
    );
    assert_eq!(
        voltage[1], 1.0,
        "the immediate island holds nominal voltage"
    );
    assert_eq!(
        energized[1], 1.0,
        "the immediate transfer energizes the bus"
    );
    assert!(
        (unserved[1] - 30.0).abs() < 1e-9,
        "1500 W for 20 ms of a 60 s step is 30 J unserved: {}",
        unserved[1]
    );
    assert_eq!(
        unserved[2], 0.0,
        "the formed island step books no further transfer energy"
    );
}

// ---------------------------------------------------------------------------
// Utility-up accounting
// ---------------------------------------------------------------------------

/// With the utility up, loads on the main bus and a sub-bus both flow: the
/// premise total and grid interchange include both, and the telemetry
/// consistency check passes over the whole premise.
#[test]
fn utility_up_accounts_for_main_and_sub_bus_loads() {
    let mut dwelling = empty_dwelling("multi-bus-up");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );
    // Hold the inline battery idle so the utility-up total is the two loads
    // alone; without a bypass model the coordinated pipeline would otherwise
    // have the battery self-consume the sub-bus load.
    dwelling.apply_control(
        "SubBattery",
        ControlSignal::PowerSetpoint {
            active_power_w: 0.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    dwelling.step().expect("nominal step");
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.total_power_w - 1500.0).abs() < 10.0,
        "premise total must include both buses, got {} W",
        telem.total_power_w
    );
    assert!(
        (telem.grid_interchange_w - 1500.0).abs() < 10.0,
        "grid interchange must include both buses, got {} W",
        telem.grid_interchange_w
    );
    assert!(!telem.islanded, "the utility is up");

    // Both bus entries report the utility voltage.
    assert_eq!(bus_entry(&dwelling, BusId::MAIN).voltage_pu, 1.0);
    assert_eq!(bus_entry(&dwelling, BusId(1)).voltage_pu, 1.0);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
}

// ---------------------------------------------------------------------------
// Utility outage
// ---------------------------------------------------------------------------

/// A utility outage drops the unbacked main bus to zero while the backed
/// sub-bus keeps serving its load from the inline battery. The published
/// grid interchange is exactly zero, the dwelling reports islanded, and the
/// main bus voltage is zero while the sub-bus stays energized.
#[test]
fn outage_keeps_backed_sub_bus_serving_its_load() {
    let mut dwelling = empty_dwelling("multi-bus-outage");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    // The outage's first step is the dead-bus step (the island's one-step
    // formation lag).
    dwelling.step().expect("outage first step");
    // The second step forms the sub-bus island.
    dwelling.step().expect("sub-bus island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded, "the sub-bus island reports islanded");
    assert_eq!(telem.grid_interchange_w, 0.0, "an island has no grid flow");
    assert_eq!(
        telem.bus_voltage_pu, 0.0,
        "the unbacked main bus is dead; bus_voltage_pu stays MAIN"
    );

    let main = bus_entry(&dwelling, BusId::MAIN);
    assert!(!main.energized, "the main bus is dead");
    assert_eq!(main.voltage_pu, 0.0);
    let sub = bus_entry(&dwelling, BusId(1));
    assert!(sub.energized, "the backed sub-bus stays energized");
    assert!(sub.islanded, "the sub-bus is islanded");
    assert_eq!(sub.voltage_pu, 1.0);

    assert!(
        delivered_load_w(&dwelling, "SubLoad") > 1.0,
        "the backed sub-bus serves its load, got {} W",
        delivered_load_w(&dwelling, "SubLoad")
    );
    assert_eq!(
        delivered_load_w(&dwelling, "MainLoad"),
        0.0,
        "the dead main bus force-offs its load"
    );

    dwelling.apply_control(
        "SubBattery",
        ControlSignal::PowerSetpoint {
            active_power_w: 0.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
    dwelling
        .set_grid_voltage(1.0)
        .expect("restore utility voltage");
    dwelling.step().expect("utility restoration step");
    let restored = dwelling.telemetry().expect("telemetry");
    assert!(
        !restored.islanded,
        "utility restoration closes every island"
    );
    assert_eq!(restored.island_unserved_w, 0.0);
    assert_eq!(restored.island_excess_w, 0.0);
    assert!(bus_entry(&dwelling, BusId::MAIN).energized);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(!bus_entry(&dwelling, BusId(1)).islanded);
    assert!(delivered_load_w(&dwelling, "MainLoad") > 1.0);
    assert!(
        (restored.grid_interchange_w - 1500.0).abs() < 1e-6,
        "the restored PCC meters both buses again, got {} W",
        restored.grid_interchange_w
    );
}

// ---------------------------------------------------------------------------
// Per-component island balance
// ---------------------------------------------------------------------------

/// The main bus is dead and the sub-bus is live: the sub-bus's imbalance is
/// reported, not cancelled against the dead main bus.
#[test]
fn dead_main_does_not_contaminate_live_sub_bus_island() {
    let mut dwelling = empty_dwelling("dead-main-isolation");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    // The sub-bus load exceeds the battery's discharge limit, so the live
    // island reports the shortfall.
    add_load(&mut dwelling, "SubLoad", 600.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        100.0,
        0.6,
        None,
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("sub-bus island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded);
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 10.0,
        "the live sub-bus reports its 500 W shortfall, got {} W",
        telem.island_unserved_w
    );
    assert_eq!(
        telem.island_excess_w, 0.0,
        "the dead main bus contributes no excess"
    );
}

/// Two disjoint live sub-bus islands: one short 500 W, one long 300 W. The
/// totals sum the components without cancellation.
#[test]
fn disjoint_live_components_do_not_cancel() {
    let mut dwelling = empty_dwelling_with_report("disjoint-islands", 0);
    // BusId(1): a 600 W load behind a 100 W battery, a 500 W shortfall.
    add_load(&mut dwelling, "SubLoad1", 600.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery1",
        BusId(1),
        Some(vec![BusId(1)]),
        100.0,
        0.6,
        None,
    );
    // BusId(2): no load, a battery commanded to discharge 300 W, so the
    // island runs a 300 W surplus.
    add_battery(
        &mut dwelling,
        "SubBattery2",
        BusId(2),
        Some(vec![BusId(2)]),
        5000.0,
        0.6,
        None,
    );
    dwelling.apply_control(
        "SubBattery2",
        ControlSignal::PowerSetpoint {
            active_power_w: -300.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded, "both sub-bus islands are live");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 10.0,
        "the short island reports 500 W, got {} W",
        telem.island_unserved_w
    );
    assert!(
        (telem.island_excess_w - 300.0).abs() < 10.0,
        "the long island reports 300 W excess (uncancelled), got {} W",
        telem.island_excess_w
    );

    // The recorded per-component columns must carry the same uncancelled
    // values: the short island's unserved power and the long island's
    // excess power, each zero on the non-matching column.
    let result = dwelling.finish().expect("finish");
    let batches = result.reports[0].batches();
    let batch = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");
    let component1_unserved = recorded_column(&batch, "Island Component 1 Unserved Power (W)");
    let component1_excess = recorded_column(&batch, "Island Component 1 Excess Power (W)");
    let component2_unserved = recorded_column(&batch, "Island Component 2 Unserved Power (W)");
    let component2_excess = recorded_column(&batch, "Island Component 2 Excess Power (W)");
    let island_step = component1_unserved.len() - 1;
    assert!(
        (component1_unserved[island_step] - 500.0).abs() < 10.0,
        "the short island records its 500 W unserved, got {} W",
        component1_unserved[island_step]
    );
    assert!(
        component1_excess[island_step].abs() < 10.0,
        "the short island records no excess, got {} W",
        component1_excess[island_step]
    );
    assert!(
        component2_unserved[island_step].abs() < 10.0,
        "the long island records no unserved power, got {} W",
        component2_unserved[island_step]
    );
    assert!(
        (component2_excess[island_step] - 300.0).abs() < 10.0,
        "the long island records its 300 W excess, got {} W",
        component2_excess[island_step]
    );
}

/// Standalone solar on a live MAIN component cannot use a separate short
/// sub-bus island as demand. The shortfall remains attributed to the sub-bus
/// and MAIN does not accumulate phantom excess.
#[test]
fn standalone_pv_does_not_serve_a_separate_island() {
    let mut dwelling = empty_dwelling("standalone-pv-component-isolation");
    add_load(&mut dwelling, "SubLoad", 600.0, BusId(1));
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.95,
        None,
    );
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        100.0,
        0.6,
        None,
    );
    add_main_pv(&mut dwelling, "MainPV", 1000.0);
    set_full_sun(&mut dwelling);

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 10.0,
        "MAIN solar must not cover the sub-bus shortfall, got {} W",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 1e-6,
        "MAIN solar must not create cross-component excess, got {} W",
        telem.island_excess_w
    );
    let pv = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "MainPV")
        .expect("MAIN PV");
    assert!(pv.telemetry().get("irradiance_w_m2").unwrap_or(0.0) > 0.0);
    assert_eq!(pv.telemetry().get("ac_power_kw"), Some(0.0));
}

/// A hybrid's DC solar remains inside its own component: with a full pack
/// and no MAIN load, it cannot serve the separate short sub-bus island or
/// create MAIN-side excess.
#[test]
fn hybrid_pv_does_not_serve_a_separate_island() {
    let mut dwelling = empty_dwelling("hybrid-pv-component-isolation");
    add_load(&mut dwelling, "SubLoad", 600.0, BusId(1));
    add_main_hybrid(&mut dwelling, "MainHybrid", 1000.0, 5000.0);
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        100.0,
        0.6,
        None,
    );
    set_full_sun(&mut dwelling);

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 10.0,
        "MAIN hybrid solar must not cover the sub-bus shortfall, got {} W",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 1e-6,
        "MAIN hybrid solar must not create cross-component excess, got {} W",
        telem.island_excess_w
    );
    let hybrid = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "MainHybrid")
        .expect("MAIN hybrid");
    assert!(hybrid.telemetry().get("dc_available_kw").unwrap_or(0.0) > 0.0);
    assert_eq!(hybrid.telemetry().get("pv_to_load_kw"), Some(0.0));
}

/// An upstream source on the dead main bus backs only the sub-bus. Its
/// discharge belongs to the live output component even though its own input
/// bus is dead, so a fully served sub-bus reports no unserved load.
#[test]
fn upstream_source_power_counts_toward_its_backed_sub_bus() {
    let mut dwelling = empty_dwelling("upstream-backed-sub-bus");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "UpstreamBattery",
        BusId::MAIN,
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("sub-bus island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(!bus_entry(&dwelling, BusId::MAIN).energized);
    assert!(
        delivered_load_w(&dwelling, "SubLoad") > 1.0,
        "the upstream battery serves the backed load"
    );
    assert!(
        telem.island_unserved_w.abs() < 1e-6,
        "the served output component must not report unserved load, got {} W",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 1e-6,
        "the balanced output component must not report excess, got {} W",
        telem.island_excess_w
    );
}

/// With separate live main and sub-bus components, upstream source power is
/// attributed exactly once: it neither inflates the main component's excess
/// nor leaves the backed component short.
#[test]
fn upstream_source_power_is_not_double_counted_across_live_components() {
    let mut dwelling = empty_dwelling("upstream-source-two-live-components");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    add_battery(
        &mut dwelling,
        "UpstreamBattery",
        BusId::MAIN,
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(bus_entry(&dwelling, BusId::MAIN).energized);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(
        telem.island_unserved_w.abs() < 1e-6,
        "both components are fully served, got {} W unserved",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 1e-6,
        "upstream discharge must not leak into main-bus excess, got {} W",
        telem.island_excess_w
    );
}

// ---------------------------------------------------------------------------
// Multiple main-bus sources
// ---------------------------------------------------------------------------

/// Two island sources on the main bus (a common battery-plus-generator or
/// two-pack setup) coexist: their availability is ORed, and neither is
/// rejected as a duplicate owner. Only non-main sub-buses reject a second
/// owner.
#[test]
fn multiple_main_bus_sources_coexist_and_island() {
    let mut dwelling = empty_dwelling("two-main-sources");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    add_battery(
        &mut dwelling,
        "BatteryA",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
    );
    add_battery(
        &mut dwelling,
        "BatteryB",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
    );

    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded, "two main-bus sources island the home");
    assert!(
        delivered_load_w(&dwelling, "MainLoad") > 1.0,
        "the islanded main load runs"
    );
}

// ---------------------------------------------------------------------------
// Fail-closed configuration
// ---------------------------------------------------------------------------

/// Every `backed_buses` shape the model cannot represent is rejected at the
/// config boundary, before any dwelling state changes.
#[test]
fn invalid_backed_buses_configs_are_rejected() {
    // Empty list.
    let err = battery_config(Some(vec![]), 5000.0, 0.6, None)
        .validate()
        .expect_err("an empty backed_buses list must be rejected");
    assert!(
        err.to_string().contains("backed_buses"),
        "the error must name backed_buses, got: {err}"
    );

    // Duplicate entries.
    let err = battery_config(Some(vec![BusId(1), BusId(1)]), 5000.0, 0.6, None)
        .validate()
        .expect_err("a duplicate backed bus must be rejected");
    assert!(err.to_string().contains("more than once"), "got: {err}");

    // Mixed main and non-main.
    let err = battery_config(Some(vec![BusId::MAIN, BusId(1)]), 5000.0, 0.6, None)
        .validate()
        .expect_err("a mixed main and non-main scope must be rejected");
    assert!(err.to_string().contains("not a mix"), "got: {err}");

    // Grid-following with an explicit scope.
    let mut cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.6, None);
    cfg.grid_forming = Some(false);
    let err = cfg
        .validate()
        .expect_err("grid_forming false with a scope must be rejected");
    assert!(err.to_string().contains("grid_forming"), "got: {err}");
}

/// A failed topology rule leaves the dwelling's roster unchanged.
#[test]
fn duplicate_sub_bus_owners_are_rejected_without_mutating_the_roster() {
    let mut dwelling = empty_dwelling("duplicate-owners");
    add_battery(
        &mut dwelling,
        "BatteryA",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );
    let before = dwelling.equipment().len();

    // A second source claiming the same sub-bus.
    let cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.6, None);
    let mut config =
        EquipmentConfig::from_typed("BatteryB".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    let err = dwelling
        .add_equipment(Box::new(bat))
        .expect_err("two sources on one component must be rejected");
    assert!(
        err.to_string().contains("backed by both"),
        "the error must name the duplicate owners, got: {err}"
    );
    assert_eq!(
        dwelling.equipment().len(),
        before,
        "a rejected source must not join the roster"
    );
}

/// A non-main bypass UPS whose AC input bus is also in its `backed_buses`
/// scope would create a `bypass_input` self-edge. Both the standalone form
/// and the two-unit overlapping form (an upstream UPS on MAIN backing bus 1
/// plus a downstream bypass UPS on bus 1 also backing bus 1) must fail closed
/// at placement without mutating the roster.
#[test]
fn bypass_ups_backing_its_own_non_main_input_bus_is_rejected() {
    let mut single = empty_dwelling("bypass-self-edge-single");
    let before_single = single.equipment().len();

    let mut cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.5, None);
    cfg.bypass_mode = true;
    let mut config =
        EquipmentConfig::from_typed("SelfLoop".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let env = single.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass Battery");

    let err = single
        .add_equipment(Box::new(bat))
        .expect_err("a bypass UPS backing its own non-main input bus must be rejected");
    let msg = err.to_string();
    let root_err = match &err {
        hares_types::HaresError::RejectedEquipment { reason, .. } => reason.as_ref(),
        other => other,
    };
    assert!(
        matches!(root_err, hares_types::HaresError::Equipment(_)),
        "expected Equipment placement error, got: {err:?}"
    );
    assert!(
        msg.contains("SelfLoop") && msg.contains("bus 1") && !msg.contains("bus bus"),
        "error must name equipment and bus without duplicated wording, got: {msg}"
    );
    assert_eq!(
        single.equipment().len(),
        before_single,
        "rejected self-edge bypass UPS must not join the roster"
    );

    // Two-unit overlapping form: upstream UPS on MAIN backs bus 1, then a
    // downstream bypass UPS wired to bus 1 also backs bus 1.
    let mut two_unit = empty_dwelling("bypass-self-edge-two-unit");
    add_bypass_battery(
        &mut two_unit,
        "UpstreamUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        None,
        Some(0.0),
    );
    let before_two = two_unit.equipment().len();

    let mut down_cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.5, None);
    down_cfg.bypass_mode = true;
    let mut down_config = EquipmentConfig::from_typed(
        "DownstreamSelfLoop".to_string(),
        "Battery".to_string(),
        down_cfg,
    )
    .unwrap();
    down_config.electrical_bus_id = BusId(1);
    let env = two_unit.latest_env().clone();
    let mut down_bat = Battery::new(down_config.clone());
    down_bat
        .init(&down_config, &env)
        .expect("init downstream bypass Battery");

    let err = two_unit
        .add_equipment(Box::new(down_bat))
        .expect_err("overlapping downstream bypass UPS backing its own input bus must be rejected");
    let msg = err.to_string();
    let root_err = match &err {
        hares_types::HaresError::RejectedEquipment { reason, .. } => reason.as_ref(),
        other => other,
    };
    assert!(
        matches!(root_err, hares_types::HaresError::Equipment(_)),
        "expected Equipment placement error, got: {err:?}"
    );
    assert!(
        msg.contains("DownstreamSelfLoop") && msg.contains("bus 1") && !msg.contains("bus bus"),
        "error must name equipment and bus without duplicated wording, got: {msg}"
    );
    assert_eq!(
        two_unit.equipment().len(),
        before_two,
        "rejected overlapping self-edge bypass UPS must not join the roster"
    );
}

/// A non-main generator is rejected: a generator is a main-bus source. The
/// topology keys the rule on `descriptor().end_use`, so the test uses a
/// scheduled load tagged with the generator end use to isolate the bus rule
/// from generator environment wiring.
#[test]
fn non_main_generator_is_rejected() {
    let mut dwelling = empty_dwelling("non-main-generator");
    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1000.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let mut config =
        EquipmentConfig::raw("SubGenerator".to_string(), "ScheduledLoad".to_string(), raw);
    config.electrical_bus_id = BusId(1);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::GENERATOR, "ScheduledLoad");
    eq.init(&config, &env).expect("init");
    let err = dwelling
        .add_equipment(Box::new(eq))
        .expect_err("a non-main generator must be rejected");
    assert!(
        err.to_string().contains("generator") && err.to_string().contains("SubGenerator"),
        "the error must name the offending generator, got: {err}"
    );
}

/// A standalone PV array on a sub-bus is rejected. As with the generator
/// rule, the topology keys on `descriptor().end_use`, so a scheduled load
/// tagged with the PV end use isolates the bus rule from PV surface wiring.
#[test]
fn non_main_standalone_pv_is_rejected() {
    let mut dwelling = empty_dwelling("non-main-pv");
    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1000.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let mut config = EquipmentConfig::raw("SubPv".to_string(), "ScheduledLoad".to_string(), raw);
    config.electrical_bus_id = BusId(1);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::PV, "ScheduledLoad");
    eq.init(&config, &env).expect("init");
    let err = dwelling
        .add_equipment(Box::new(eq))
        .expect_err("a non-main standalone PV must be rejected");
    assert!(
        err.to_string().contains("PV") && err.to_string().contains("SubPv"),
        "the error must name the offending PV, got: {err}"
    );
}

/// A V2G-capable EV on a sub-bus is rejected; an ordinary charging EV on a
/// sub-bus is allowed.
#[test]
fn bidirectional_ev_on_sub_bus_is_rejected_but_a_plain_load_is_allowed() {
    let mut dwelling = empty_dwelling("non-main-ev");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));

    let env = dwelling.latest_env().clone();
    let mut cfg = hares_equipment::EvConfig {
        equipment_id: None,
        capacity_j: 8.0 * 3.6e6,
        charging_level: None,
        max_charging_power_w: 11_500.0,
        charging_efficiency: None,
        l1_current_a: None,
        l1_voltage_v: None,
        soc_max: None,
        initial_soc: Some(0.6),
        battery_temp_c: Some(20.0),
        min_charge_temp_c: None,
        full_power_temp_c: None,
        heater_power_w: Some(0.0),
        heater_threshold_c: None,
        thermal_mass_j_per_k: None,
        ua_w_per_k: None,
        n_series: None,
        n_parallel: None,
        cell_resistance_ohm: None,
        v2l_enabled: Some(false),
        v2l_soc_reserve: None,
        v2l_max_discharge_w: None,
        v2g_enabled: Some(true),
        v2g_soc_reserve: None,
        v2g_max_discharge_w: Some(5000.0),
        chemistry: None,
        fuel_economy_j_per_m: None,
        ready_soc: None,
        charging_strategy: None,
        plug_in_policy: None,
        power_limit_w: None,
        initial_connection_state: None,
        driver_mode: None,
        power_factor: None,
        charger_capacity_va: None,
        cc_cv_transition_soc: None,
        charging_priority: None,
        discharge_respects_deadline: true,
        der_1547: None,
    };
    let mut config =
        EquipmentConfig::from_typed("V2gEv".to_string(), "EV".to_string(), cfg.clone()).unwrap();
    config.electrical_bus_id = BusId(1);
    let mut ev = hares_equipment::ev::Ev::new(config.clone());
    ev.init(&config, &env).expect("init EV");
    let err = dwelling
        .add_equipment(Box::new(ev))
        .expect_err("a V2G EV on a sub-bus must be rejected");
    assert!(
        err.to_string().contains("V2G") && err.to_string().contains("V2gEv"),
        "the error must name the V2G vehicle, got: {err}"
    );

    // The same vehicle without V2G is an ordinary load and is accepted.
    cfg.v2g_enabled = Some(false);
    let mut config =
        EquipmentConfig::from_typed("PlainEv".to_string(), "EV".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let mut ev = hares_equipment::ev::Ev::new(config.clone());
    ev.init(&config, &env).expect("init plain EV");
    dwelling
        .add_equipment(Box::new(ev))
        .expect("an ordinary EV load on a sub-bus must be accepted");
}

/// A V2L-only EV or an unscoped whole-home battery wired to a non-main
/// sub-bus must be rejected with a clear placement error naming the
/// equipment and bus, not a misleading topology-cycle diagnosis.
#[test]
fn unscoped_whole_home_sources_on_sub_bus_fail_with_placement_error_not_cycle() {
    let mut dwelling = empty_dwelling("non-main-v2l-ev");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));

    let env = dwelling.latest_env().clone();
    let v2l_cfg = hares_equipment::EvConfig {
        equipment_id: None,
        capacity_j: 8.0 * 3.6e6,
        charging_level: None,
        max_charging_power_w: 11_500.0,
        charging_efficiency: None,
        l1_current_a: None,
        l1_voltage_v: None,
        soc_max: None,
        initial_soc: Some(0.6),
        battery_temp_c: Some(20.0),
        min_charge_temp_c: None,
        full_power_temp_c: None,
        heater_power_w: Some(0.0),
        heater_threshold_c: None,
        thermal_mass_j_per_k: None,
        ua_w_per_k: None,
        n_series: None,
        n_parallel: None,
        cell_resistance_ohm: None,
        v2l_enabled: Some(true),
        v2l_soc_reserve: None,
        v2l_max_discharge_w: Some(3600.0),
        v2g_enabled: Some(false),
        v2g_soc_reserve: None,
        v2g_max_discharge_w: None,
        chemistry: None,
        fuel_economy_j_per_m: None,
        ready_soc: None,
        charging_strategy: None,
        plug_in_policy: None,
        power_limit_w: None,
        initial_connection_state: None,
        driver_mode: None,
        power_factor: None,
        charger_capacity_va: None,
        cc_cv_transition_soc: None,
        charging_priority: None,
        discharge_respects_deadline: true,
        der_1547: None,
    };
    let mut ev_config =
        EquipmentConfig::from_typed("V2lEv".to_string(), "EV".to_string(), v2l_cfg).unwrap();
    ev_config.electrical_bus_id = BusId(1);
    let mut ev = hares_equipment::ev::Ev::new(ev_config.clone());
    ev.init(&ev_config, &env).expect("init V2L EV");
    let ev_err = dwelling
        .add_equipment(Box::new(ev))
        .expect_err("a V2L-only EV on a sub-bus must be rejected");
    let ev_msg = ev_err.to_string();
    assert!(
        ev_msg.contains("V2lEv") && ev_msg.contains('1') && !ev_msg.contains("cycle"),
        "a V2L-only EV on a sub-bus must fail with a placement error, not a cycle error: {ev_msg}"
    );

    let bat_cfg = battery_config(None, 5000.0, 0.6, None);
    let mut bat_config =
        EquipmentConfig::from_typed("UnscopedSubBat".to_string(), "Battery".to_string(), bat_cfg)
            .unwrap();
    bat_config.electrical_bus_id = BusId(1);
    let mut bat = Battery::new(bat_config.clone());
    bat.init(&bat_config, &env).expect("init unscoped battery");
    let bat_err = dwelling
        .add_equipment(Box::new(bat))
        .expect_err("an unscoped whole-home battery on a sub-bus must be rejected");
    let bat_msg = bat_err.to_string();
    assert!(
        bat_msg.contains("UnscopedSubBat") && bat_msg.contains('1') && !bat_msg.contains("cycle"),
        "an unscoped battery on a sub-bus must fail with a placement error, not a cycle error: {bat_msg}"
    );
}

/// An automatically controlled battery on a sub-bus is rejected: there is
/// no bus-scoped controller, so a non-Manual BMS would balance the whole
/// premise against a sub-bus battery.
#[test]
fn automatic_bms_battery_on_sub_bus_is_rejected() {
    let mut dwelling = empty_dwelling("sub-bus-auto-bms");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));

    let cfg = battery_config(
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        Some(
            "{\"SelfConsumption\":{\"min_soc\":0.1,\"max_soc\":0.9,\"solar_only_charging\":false}}",
        ),
    );
    let mut config =
        EquipmentConfig::from_typed("AutoBattery".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    let err = dwelling
        .add_equipment(Box::new(bat))
        .expect_err("an automatic BMS battery on a sub-bus must be rejected");
    assert!(
        err.to_string().contains("automatic BMS"),
        "the error must explain the missing bus-scoped controller, got: {err}"
    );
}

/// A whole-home scope is not a bus-scoped controller: on a multi-bus
/// dwelling an automatic external BMS must explicitly scope its battery to
/// MAIN rather than implicitly controlling every backed component.
#[test]
fn caller_supplied_automatic_bms_with_whole_home_scope_is_rejected() {
    let mut dwelling = empty_dwelling("whole-home-caller-bms");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.6,
        None,
    );
    let actors_before = dwelling.actor_count();

    let err = dwelling
        .add_actor(Box::new(automatic_bms("WholeHome")))
        .expect_err("an unscoped automatic BMS must not control a multi-bus source");
    assert!(
        err.to_string().contains("automatic BMS") && err.to_string().contains("WholeHome"),
        "the error must name the unscoped controller and battery, got: {err}"
    );
    assert_eq!(
        dwelling.actor_count(),
        actors_before,
        "the rejected actor must not join the roster"
    );
}

/// A caller-supplied non-Manual BMS follows the same bus-scope rule as the
/// built-in actor seeded from battery config.
#[test]
fn caller_supplied_automatic_bms_on_sub_bus_is_rejected() {
    let mut dwelling = empty_dwelling("sub-bus-caller-bms");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );

    let err = dwelling
        .add_actor(Box::new(automatic_bms("SubBattery")))
        .expect_err("a caller-supplied automatic BMS on a sub-bus must be rejected");
    assert!(
        err.to_string().contains("automatic BMS") && err.to_string().contains("SubBattery"),
        "the error must name the unscoped controller and battery, got: {err}"
    );
}

/// A single-bus bypass UPS has no sub-bus scope to trigger the generic
/// automatic-controller rejection, so its own pass-through contract must
/// reject an actor-owning external BMS at registration.
#[test]
fn single_bus_bypass_rejects_automatic_bms_actor() {
    let mut dwelling = empty_dwelling("single-bus-bypass-automatic-bms");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    let mut cfg = battery_config(Some(vec![BusId::MAIN]), 5000.0, 0.6, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(0.0);
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init bypass battery");
    dwelling
        .add_equipment(Box::new(battery))
        .expect("add bypass battery");

    let err = dwelling
        .add_actor(Box::new(automatic_bms("InlineUps")))
        .expect_err("an automatic BMS cannot own a pass-through UPS");
    assert!(
        err.to_string().contains("bypass") && err.to_string().contains("InlineUps"),
        "the error must name the bypass contract and UPS, got: {err}"
    );
}

/// Replacement revalidates a surviving caller-supplied BMS against the
/// proposed bus scope and leaves the original equipment installed on failure.
#[test]
fn replacement_revalidates_caller_supplied_bms_bus_scope() {
    let mut dwelling = empty_dwelling("replacement-caller-bms");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "Battery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    dwelling
        .add_actor(Box::new(automatic_bms("Battery")))
        .expect("an automatic BMS scoped to MAIN is valid in a multi-bus dwelling");
    dwelling.step().expect("first step");

    let cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.6, None);
    let mut config =
        EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let env = dwelling.latest_env().clone();
    let mut battery = Battery::new(config.clone());
    battery.init(&config, &env).expect("init Battery");
    let err = match dwelling.replace_equipment("Battery", Box::new(battery)) {
        Err(err) => err,
        Ok(_) => panic!("replacement must revalidate the surviving BMS's bus scope"),
    };
    assert!(
        err.to_string().contains("automatic BMS") && err.to_string().contains("Battery"),
        "the error must name the unscoped controller and battery, got: {err}"
    );

    let original = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Battery")
        .expect("the rejected replacement leaves the original installed");
    assert_eq!(original.electrical_bus_id(), BusId::MAIN);
    assert_eq!(original.backed_buses(), Some(&[BusId::MAIN][..]));
}

/// A cycle in the backing graph (a source on BusId(1) backing BusId(2)
/// while another on BusId(2) backs BusId(1)) is rejected.
#[test]
fn cyclic_backing_graph_is_rejected() {
    let mut dwelling = empty_dwelling("cyclic-backing");
    // The first source assembles: it backs BusId(2) from BusId(1).
    add_battery(
        &mut dwelling,
        "BatteryA",
        BusId(1),
        Some(vec![BusId(2)]),
        5000.0,
        0.6,
        None,
    );

    // The second source closes the loop: it backs BusId(1) from BusId(2).
    let cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.6, None);
    let mut config =
        EquipmentConfig::from_typed("BatteryB".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(2);
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    let err = dwelling
        .add_equipment(Box::new(bat))
        .expect_err("a cyclic backing graph must be rejected");
    assert!(
        err.to_string().contains("cycle"),
        "the error must name the cycle, got: {err}"
    );
}

/// A source cannot back the MAIN input that ultimately feeds its own
/// non-main wiring. That reverse claim is a backing cycle, not a supported
/// whole-home source placement.
#[test]
fn non_main_source_backing_main_is_rejected_as_a_cycle() {
    let mut dwelling = empty_dwelling("main-backfeed-cycle");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);

    let cfg = battery_config(Some(vec![BusId::MAIN]), 5000.0, 0.6, None);
    let mut config =
        EquipmentConfig::from_typed("Backfeed".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(1);
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init Battery");
    let err = dwelling
        .add_equipment(Box::new(battery))
        .expect_err("a non-main source backing MAIN forms a cycle");
    assert!(
        err.to_string().contains("cycle") && err.to_string().contains("Backfeed"),
        "the error must name the cycle and source, got: {err}"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Backfeed")
    );
}

/// A backed sub-bus with no loads attached assembles (loads may be added
/// later) and records a structured warning.
#[test]
fn empty_backed_sub_bus_warns_instead_of_failing() {
    let mut dwelling = empty_dwelling("empty-backed-bus");
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId::MAIN,
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );
    dwelling.step().expect("nominal step");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    dwelling.step().expect("outage first step");
    dwelling
        .step()
        .expect("an empty upstream-backed bus steps after island formation");
    let result = dwelling.finish().expect("the run finishes");
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.source.as_ref() == "bus_topology"
                && w.message.contains("no loads attached")),
        "an empty backed sub-bus must warn, got: {:?}",
        result.warnings
    );
}

/// After stepping begins, equipment may only join a bus the frozen
/// port-slot table already carries: a new undeclared sub-bus is rejected.
#[test]
fn dynamic_add_on_an_undeclared_bus_is_rejected() {
    let mut dwelling = empty_dwelling("dynamic-undeclared-bus");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    dwelling.step().expect("first step");

    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let mut config = EquipmentConfig::raw("LateLoad".to_string(), "ScheduledLoad".to_string(), raw);
    config.electrical_bus_id = BusId(2);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "ScheduledLoad");
    eq.init(&config, &env).expect("init");
    let err = dwelling
        .add_equipment(Box::new(eq))
        .expect_err("a mid-run undeclared bus must be rejected");
    assert!(
        err.to_string().contains("LateLoad"),
        "the error must name the offending equipment, got: {err}"
    );
}

/// Replacement follows the same frozen-bus rule and leaves the original
/// equipment installed when its proposed output scope names a new bus.
#[test]
fn dynamic_replace_with_an_undeclared_output_bus_is_rejected_atomically() {
    let mut dwelling = empty_dwelling("dynamic-replace-undeclared-bus");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    dwelling.step().expect("first step");
    let before = dwelling.equipment().len();

    let cfg = battery_config(Some(vec![BusId(2)]), 5000.0, 0.6, None);
    let mut config =
        EquipmentConfig::from_typed("Replacement".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut battery = Battery::new(config.clone());
    battery.init(&config, &env).expect("init Battery");
    let err = match dwelling.replace_equipment("SubLoad", Box::new(battery)) {
        Err(err) => err,
        Ok(_) => panic!("a replacement cannot declare a new bus after stepping"),
    };
    assert!(
        err.to_string().contains("Replacement") && err.to_string().contains("BusId(2)"),
        "the error must name the replacement and undeclared bus, got: {err}"
    );
    assert_eq!(dwelling.equipment().len(), before);
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "SubLoad"),
        "the rejected replacement leaves the original equipment installed"
    );
}

// ---------------------------------------------------------------------------
// Inline bypass UPS
// ---------------------------------------------------------------------------

/// With the utility up an inline bypass UPS passes its downstream load
/// through: both buses appear in the premise totals, the UPS reports
/// `bypass_active == 1` with the downstream load as `pass_through_power_kw`,
/// and the pack does not discharge. On outage the UPS islands the backed bus.
#[test]
fn inline_bypass_ups_passes_through_utility_up_and_islands_on_outage() {
    let mut dwelling = empty_dwelling("bypass-ups-w5");
    add_load(&mut dwelling, "MainLoad", 1000.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        Some(3000.0),
        Some(0.0),
    );

    dwelling.step().expect("utility-up bypass step");
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(!telem.islanded, "the utility is up");
    assert!(
        (telem.total_power_w - 1500.0).abs() < 10.0,
        "both buses appear in the premise total, got {} W",
        telem.total_power_w
    );
    assert!(
        (telem.grid_interchange_w - 1500.0).abs() < 10.0,
        "grid interchange includes both buses, got {} W",
        telem.grid_interchange_w
    );
    let ups = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .expect("inline UPS");
    assert_eq!(ups.telemetry().get("bypass_active"), Some(1.0));
    assert!(
        (ups.telemetry().get("pass_through_power_kw").unwrap_or(-1.0) - 500.0).abs() < 1e-6,
        "pass-through power is the downstream load, got {:?}",
        ups.telemetry().get("pass_through_power_kw")
    );
    assert!(
        ups.telemetry().get("active_power_kw").unwrap_or(-1.0) >= -1e-9,
        "the pack never discharges in bypass, got {:?}",
        ups.telemetry().get("active_power_kw")
    );

    // Outage: the backed bus islands on the UPS, MAIN drops to zero.
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("sub-bus island formation");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded, "the backed sub-bus islands");
    assert_eq!(telem.grid_interchange_w, 0.0);
    assert_eq!(bus_entry(&dwelling, BusId::MAIN).voltage_pu, 0.0);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(delivered_load_w(&dwelling, "SubLoad") > 1.0);
    assert_eq!(delivered_load_w(&dwelling, "MainLoad"), 0.0);
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the UPS covers its backed load exactly, got {} W",
        telem.island_unserved_w
    );
    let ups = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .expect("inline UPS");
    assert_eq!(ups.telemetry().get("bypass_active"), Some(0.0));
}

/// A single-bus bypass UPS supplies both the served load and its own AC
/// auxiliaries from the pack, leaving no phantom island shortfall.
#[test]
fn single_bus_bypass_island_covers_its_ac_auxiliaries() {
    let mut dwelling = empty_dwelling("single-bus-bypass-auxiliaries");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    let mut cfg = battery_config(Some(vec![BusId::MAIN]), 5000.0, 0.6, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(0.0);
    cfg.standby_power_w = Some(50.0);
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &dwelling.latest_env().clone())
        .expect("init bypass battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add bypass battery");

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("single-bus island");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1e-6,
        "the pack must cover the load and its 50 W standby draw, got {} W unserved",
        telem.island_unserved_w
    );
}

/// A whole-home source on MAIN plus an inline bypass UPS on `BusId(1)` forms
/// one live component during whole-home islanding and transitions cleanly to
/// a UPS-only island when the whole-home source stops, with zero phantom
/// imbalance at each step and a clean recovery when the utility returns.
#[test]
fn whole_home_source_and_inline_bypass_ups_transition_cleanly() {
    let mut dwelling = empty_dwelling("bypass-ups-w8");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    // Whole-home battery on MAIN with no scope: it backs every declared bus.
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.8,
        None,
    );
    // Inline bypass UPS on MAIN backing only bus 1.
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.8,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");

    // Whole-home island: one {MAIN, 1} live component, fully balanced.
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("whole-home island formation");
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded);
    assert!(bus_entry(&dwelling, BusId::MAIN).energized);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the whole-home island balances, got {} W unserved",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 1.0,
        "no phantom imbalance, got {} W excess",
        telem.island_excess_w
    );

    // Stop the whole-home source: only the UPS island remains. The control
    // is dispatched on the next step, so the island drop lands the step
    // after that.
    dwelling.apply_control("WholeHome", ControlSignal::GridConnect { connected: false });
    dwelling.step().expect("apply the whole-home disconnect");
    dwelling.step().expect("UPS-only island");
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(telem.islanded, "the UPS-only island reports islanded");
    assert_eq!(
        bus_entry(&dwelling, BusId::MAIN).voltage_pu,
        0.0,
        "the unbacked main bus is dead"
    );
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(delivered_load_w(&dwelling, "SubLoad") > 1.0);
    assert_eq!(delivered_load_w(&dwelling, "MainLoad"), 0.0);
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the UPS covers the backed load, got {} W unserved",
        telem.island_unserved_w
    );

    // Utility recovery closes every island.
    dwelling.set_grid_voltage(1.0).expect("utility restoration");
    dwelling.step().expect("recovery step");
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(!telem.islanded, "recovery closes the island");
    assert!(bus_entry(&dwelling, BusId::MAIN).energized);
    assert!(bus_entry(&dwelling, BusId(1)).energized);
    assert!(
        (telem.grid_interchange_w - 1300.0).abs() < 10.0,
        "the restored PCC meters both buses, got {} W",
        telem.grid_interchange_w
    );
}

/// A downstream overload is a run-stopping invariant breach, not an
/// equipment failure the generic rollback budget can tolerate and continue.
#[test]
fn bypass_overload_fails_the_dwelling_step_without_mutating_soc() {
    let mut dwelling = empty_dwelling("bypass-overload-fail-closed");
    add_load(&mut dwelling, "SubLoad", 1500.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        Some(1000.0),
        Some(1000.0),
    );
    let soc_before = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");

    let err = dwelling
        .step()
        .expect_err("the first overloaded step must fail closed");
    match err {
        hares_types::HaresError::InvariantViolation { check_name, .. } => {
            assert!(check_name.contains("pass_through_limit"), "{check_name}");
            assert!(check_name.contains("InlineUps"), "{check_name}");
        }
        other => panic!("expected the pass-through invariant, got {other:?}"),
    }
    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");
    assert_eq!(soc_after, soc_before, "the overload must not commit SOC");
}

/// The bypass rating applies to the ZIP-adjusted downstream load, not its
/// raw nominal-watt port contribution. A utility swell can therefore breach
/// the continuous rating even when the raw load equals that rating.
#[test]
fn bypass_overload_uses_the_zip_adjusted_downstream_load() {
    let mut dwelling = empty_dwelling("bypass-overload-zip-adjusted");
    dwelling.electrical_solver =
        hares_envelope::ElectricalSolver::new(hares_envelope::ElectricalSolverConfig {
            zip: hares_envelope::SolverZipCoefficients::new(0.0, 1.0, 0.0)
                .expect("pure-current ZIP coefficients"),
            nominal_voltage_pu: 1.0,
        })
        .expect("electrical solver");
    add_load_with_zip(
        &mut dwelling,
        "SubLoad",
        1000.0,
        BusId(1),
        Some(hares_physics::zip::ZipLoad::reactive_only(
            0.0, 0.0, 1.0, 0.0,
        )),
    );
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        Some(1000.0),
        Some(1000.0),
    );
    dwelling
        .set_grid_voltage(1.2)
        .expect("the utility swell is in the admitted band");
    let soc_before = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");

    let err = dwelling
        .step()
        .expect_err("1200 W of adjusted downstream load exceeds the 1000 W rating");
    assert!(
        matches!(err, hares_types::HaresError::InvariantViolation { .. })
            && err.to_string().contains("pass_through_limit"),
        "expected the pass-through invariant, got {err:?}"
    );
    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");
    assert_eq!(soc_after, soc_before, "the overload must not commit SOC");
}

/// A discharge command while the bypass input is live is a caller error,
/// not a recoverable equipment failure that the dwelling may tolerate.
#[test]
fn bypass_discharge_command_fails_the_dwelling_step() {
    let mut dwelling = empty_dwelling("bypass-discharge-fail-closed");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
    );
    dwelling.apply_control(
        "InlineUps",
        ControlSignal::PowerSetpoint {
            active_power_w: -1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    let err = dwelling
        .step()
        .expect_err("the bypass discharge command must fail closed");
    assert!(
        matches!(err, hares_types::HaresError::Control(_)) && err.to_string().contains("bypass"),
        "expected the typed bypass control rejection, got {err:?}"
    );
}

#[test]
fn immediate_bypass_overload_fails_closed_against_the_scaled_rating() {
    let mut dwelling = empty_dwelling("immediate-bypass-overload");
    add_load(&mut dwelling, "SubLoad", 1000.0, BusId(1));
    add_battery_with_island_transfer(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.9,
        None,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    add_bypass_battery_with_island_transfer(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        Some(1000.0),
        Some(1000.0),
        None,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    dwelling
        .step()
        .expect("the utility-up load is at the rating");
    let soc_before = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");
    dwelling.apply_control(
        "SubLoad",
        ControlSignal::PowerSetpoint {
            active_power_w: 1500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
    dwelling.set_grid_voltage(0.0).expect("outage");

    let err = dwelling
        .step()
        .expect_err("750 W served exceeds the 500 W transfer-step rating");
    assert!(
        matches!(err, hares_types::HaresError::InvariantViolation { .. })
            && err.to_string().contains("pass_through_limit"),
        "expected the pass-through invariant, got {err:?}"
    );
    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UPS SOC");
    assert_eq!(soc_after, soc_before, "the overload must not commit SOC");
}

/// While a whole-home source holds the input island live, the downstream UPS
/// may recharge through bypass. The upstream source sees and serves that
/// recharge in the same step rather than treating the pre-source net as a
/// reason to suppress it.
#[test]
fn whole_home_island_supplies_bypass_recharge_in_the_same_step() {
    let mut dwelling = empty_dwelling("bypass-upstream-island-recharge");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.9,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.4,
        None,
        Some(1000.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("whole-home island");

    let ups_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("active_power_kw"))
        .expect("UPS active power");
    assert!(
        (ups_w - 1000.0).abs() < 1.0,
        "the live upstream island must supply the capped recharge, got {ups_w} W"
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the upstream source must cover load plus recharge, got {} W unserved",
        telem.island_unserved_w
    );
}

/// A bypass UPS yields to the upstream source's actual capability: when the
/// source's headroom is less than the load plus the recharge cap, the UPS
/// recharges only into the remaining headroom and the island stays balanced.
#[test]
fn bypass_recharge_yields_to_bounded_upstream_headroom() {
    let mut dwelling = empty_dwelling("bypass-upstream-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    // 1500 W capability against 1300 W load leaves 200 W for the recharge,
    // far below the UPS's 1000 W cap.
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        1500.0,
        0.9,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.4,
        None,
        Some(1000.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("whole-home island");

    let ups_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "InlineUps")
        .and_then(|eq| eq.telemetry().get("active_power_kw"))
        .expect("UPS active power");
    assert!(
        (ups_w - 200.0).abs() < 1.0,
        "the recharge must stop at the upstream headroom, got {ups_w} W"
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the bounded recharge must not shed island load, got {} W unserved",
        telem.island_unserved_w
    );
}

/// In a nested bypass chain (`WholeHome` -> `UpsA` -> `UpsB`), `UpsA` is
/// passing through on the outage step and will not discharge its pack. The
/// upstream-capability bound for `UpsB`'s recharge must exclude `UpsA` so
/// `UpsB` yields to the real 1500 W upstream source and does not fabricate
/// stored energy or shed island load.
#[test]
fn nested_bypass_recharge_excludes_passing_through_upstream_ups() {
    let mut dwelling = empty_dwelling("nested-bypass-headroom");
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        1500.0,
        0.9,
        None,
    );
    add_load(&mut dwelling, "Load2", 100.0, BusId(2));
    add_bypass_battery(
        &mut dwelling,
        "UpsA",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsB",
        BusId(1),
        vec![BusId(2)],
        0.4,
        None,
        Some(5000.0),
    );

    form_upstream_island(&mut dwelling);

    let soc_before = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsB")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UpsB soc");
    let capacity_derate = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsB")
        .and_then(|eq| eq.telemetry().get("capacity_derate"))
        .expect("UpsB capacity derate");
    dwelling.step().expect("recharge step");
    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsB")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("UpsB soc");
    let ups_b_w = equipment_active_power_w(&dwelling, "UpsB");
    let telem = dwelling.telemetry().expect("telemetry");
    // SOC integrates against the temperature-derated capacity, so the cell
    // energy the pack actually absorbed is the SOC delta times the effective
    // capacity, not the nominal nameplate.
    let effective_capacity_j = 10.0 * 3.6e6 * capacity_derate;
    let stored_gain_j = (soc_after - soc_before) * effective_capacity_j;

    assert!(
        ups_b_w <= 1400.0 + 1.0,
        "downstream UPS recharge must not exceed the real 1500 W upstream source \
         minus the 100 W load, got {ups_b_w} W"
    );
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "bounded nested recharge must not shed island load, got {} W unserved",
        telem.island_unserved_w
    );
    assert!(
        stored_gain_j <= 1400.0 * 60.0 + 1.0,
        "downstream UPS stored energy gain ({stored_gain_j} J) must not exceed \
         real upstream headroom over the 60 s step"
    );
}

/// An upstream bypass UPS whose input is dead is itself the island source,
/// not a pass-through load. Its real discharge capability must remain
/// available to a downstream UPS's recharge.
#[test]
fn nested_bypass_recharge_counts_islanding_upstream_ups() {
    let mut dwelling = empty_dwelling("nested-bypass-islanding-source");
    add_load(&mut dwelling, "Load2", 100.0, BusId(2));
    add_bypass_battery(
        &mut dwelling,
        "UpsA",
        BusId::MAIN,
        vec![BusId(1)],
        0.9,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsB",
        BusId(1),
        vec![BusId(2)],
        0.4,
        None,
        Some(5000.0),
    );

    form_upstream_island(&mut dwelling);

    let ups_a_w = equipment_active_power_w(&dwelling, "UpsA");
    let ups_b_w = equipment_active_power_w(&dwelling, "UpsB");
    assert!(
        ups_a_w < -4800.0,
        "the islanding upstream UPS must supply the downstream recharge, got {ups_a_w} W"
    );
    assert!(
        ups_b_w > 4800.0,
        "the downstream UPS may recharge from the real 5000 W upstream pack, got {ups_b_w} W"
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the islanding upstream pack must cover the recharge and load, got {} W unserved",
        telem.island_unserved_w
    );
}

/// Parallel bypass UPSes passing through the same upstream island cannot
/// donate their idle packs to one another's recharge headroom. The first
/// UPS may use the real source's remaining 1400 W; its sibling must then
/// wait rather than overloading the island.
#[test]
fn parallel_bypass_recharge_excludes_passing_through_sibling_ups() {
    let mut dwelling = empty_dwelling("parallel-bypass-headroom");
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        1500.0,
        0.9,
        None,
    );
    add_load(&mut dwelling, "Load1", 50.0, BusId(1));
    add_load(&mut dwelling, "Load2", 50.0, BusId(2));
    add_bypass_battery(
        &mut dwelling,
        "UpsA",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        None,
        Some(5000.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsB",
        BusId::MAIN,
        vec![BusId(2)],
        0.4,
        None,
        Some(5000.0),
    );

    form_upstream_island(&mut dwelling);
    dwelling.step().expect("recharge step");

    let ups_a_w = equipment_active_power_w(&dwelling, "UpsA");
    let ups_b_w = equipment_active_power_w(&dwelling, "UpsB");
    assert!(
        (ups_a_w - 1400.0).abs() < 1.0,
        "the first UPS may use the real 1500 W source minus the 100 W load, got {ups_a_w} W"
    );
    assert!(
        ups_b_w.abs() < 1.0,
        "the sibling UPS must wait once the real upstream headroom is committed, got {ups_b_w} W"
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "parallel UPS recharge must not shed island load, got {} W unserved",
        telem.island_unserved_w
    );
}

#[test]
fn immediate_hybrid_upstream_uses_scaled_solar_for_bypass_recharge() {
    let mut dwelling = empty_dwelling("immediate-hybrid-upstream-recharge");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_main_hybrid_with_island_transfer(
        &mut dwelling,
        "WholeHomeHybrid",
        1000.0,
        1500.0,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    add_inline_recharge_ups(&mut dwelling);
    set_full_sun(&mut dwelling);

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the half-energized transfer step");

    assert_inline_input_power_and_balance(&dwelling, 100.0);
}

#[test]
fn immediate_upstream_island_bounds_bypass_recharge_by_scaled_headroom() {
    let mut dwelling = empty_dwelling("immediate-upstream-recharge-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery_with_island_transfer(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        1500.0,
        0.9,
        None,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    add_inline_recharge_ups(&mut dwelling);

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the half-energized transfer step");

    // The source offers 750 W, the house draws 650 W, and the UPS's own
    // recharge ceiling is 500 W. Only 100 W of headroom remains.
    assert_inline_input_power_and_balance(&dwelling, 100.0);
}

#[test]
fn immediate_upstream_island_scales_the_bypass_recharge_cap() {
    let mut dwelling = empty_dwelling("immediate-upstream-recharge-cap");
    add_load(&mut dwelling, "SubLoad", 100.0, BusId(1));
    add_battery_with_island_transfer(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.9,
        None,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    add_bypass_battery(
        &mut dwelling,
        "InlineUps",
        BusId::MAIN,
        vec![BusId(1)],
        0.4,
        None,
        Some(100.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the half-energized transfer step");

    assert_inline_input_power_and_balance(&dwelling, 50.0);
}

/// Upstream headroom must cover the UPS's input-side auxiliaries and bypass
/// loss as well as its pack recharge.
#[test]
fn bypass_recharge_reserves_upstream_headroom_for_input_losses() {
    let mut dwelling = empty_dwelling("bypass-input-loss-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        1500.0,
        0.9,
        None,
    );
    let mut cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.4, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(0.9);
    cfg.bypass_charge_limit_w = Some(1000.0);
    cfg.standby_power_w = Some(50.0);
    let config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &dwelling.latest_env().clone())
        .expect("init bypass battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add bypass battery");
    form_upstream_island(&mut dwelling);

    // The 1500 W source has 200 W beyond the 1300 W house load. The UPS
    // spends 50 W on standby and 55.56 W on bypass loss before pack recharge.
    assert_inline_input_power_and_balance(&dwelling, 200.0);
}

/// Generator ramp and parasitic limits narrow the same-step supply available
/// for downstream recharge, not just the generator's eventual nameplate output.
#[test]
fn bypass_recharge_yields_to_generator_ramp_and_parasitic_limits() {
    let mut dwelling = empty_dwelling("bypass-generator-deliverable-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    let typed: hares_equipment::GeneratorConfig = serde_json::from_value(serde_json::json!({
        "rated_power_w": 5000.0,
        "fuel_type": "Gas",
        "efficiency_type": "constant",
        "eta_electric": 0.3,
        "standby_mode": true,
        "delta_w_per_s": 30.0,
        "parasitic_fraction": 0.1
    }))
    .expect("generator config");
    let config = EquipmentConfig::from_typed(
        "WholeHomeGenerator".to_string(),
        "Gas Generator".to_string(),
        typed,
    )
    .expect("typed generator config");
    let mut generator = hares_equipment::EquipmentRegistry::new()
        .create("Gas Generator", config.clone())
        .expect("create generator");
    generator
        .init(&config, &dwelling.latest_env().clone())
        .expect("init generator");
    dwelling
        .add_equipment(generator)
        .expect("add whole-home generator");
    add_inline_recharge_ups(&mut dwelling);
    form_upstream_island(&mut dwelling);

    // Sixty seconds of ramp permits 1800 W gross, or 1620 W after the
    // parasitic load. The 1300 W house load leaves 320 W for recharge.
    assert_inline_input_power_and_balance(&dwelling, 320.0);
}

/// A hybrid upstream source cannot deliver its pack's full nameplate through
/// a smaller shared inverter, so the downstream UPS recharges only into the
/// inverter headroom remaining after the house load.
#[test]
fn bypass_recharge_yields_to_upstream_hybrid_inverter_limit() {
    let mut dwelling = empty_dwelling("bypass-hybrid-inverter-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_main_hybrid(&mut dwelling, "WholeHomeHybrid", 1000.0, 1500.0);
    add_inline_recharge_ups(&mut dwelling);
    form_upstream_island(&mut dwelling);

    assert_inline_input_power_and_balance(&dwelling, 200.0);
}

/// An AC-coupled upstream battery's configured delivery limit also bounds
/// the supply it can offer a downstream UPS during the same islanded step.
#[test]
fn bypass_recharge_yields_to_upstream_battery_export_limit() {
    let mut dwelling = empty_dwelling("bypass-battery-export-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    let mut cfg = battery_config(None, 5000.0, 0.9, None);
    cfg.export_limit_w = Some(1500.0);
    let config = EquipmentConfig::from_typed("WholeHome".to_string(), "Battery".to_string(), cfg)
        .expect("typed battery config");
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init whole-home battery");
    dwelling
        .add_equipment(Box::new(battery))
        .expect("add whole-home battery");
    add_inline_recharge_ups(&mut dwelling);
    form_upstream_island(&mut dwelling);

    assert_inline_input_power_and_balance(&dwelling, 200.0);
}

/// The upstream pack's electrical ceiling, not only its nameplate rating,
/// bounds the recharge a downstream bypass UPS may draw.
#[test]
fn bypass_recharge_yields_to_upstream_pack_electrical_limit() {
    let mut dwelling = empty_dwelling("bypass-pack-electrical-headroom");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    let mut cfg = battery_config(None, 5000.0, 0.9, None);
    cfg.n_series = Some(96);
    cfg.n_parallel = Some(1);
    cfg.cell_resistance_ohm = Some(0.2);
    cfg.discharge_efficiency = Some(0.97);
    let config = EquipmentConfig::from_typed("WholeHome".to_string(), "Battery".to_string(), cfg)
        .expect("typed battery config");
    let mut battery = Battery::new(config.clone());
    battery
        .init(&config, &dwelling.latest_env().clone())
        .expect("init whole-home battery");
    dwelling
        .add_equipment(Box::new(battery))
        .expect("add whole-home battery");
    add_inline_recharge_ups(&mut dwelling);
    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");

    // Evaluate the physical bound independently at the SOC the coordinator
    // will see before the upstream source steps.
    let source_soc = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "WholeHome")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("upstream SOC");
    let cell_ocv = hares_equipment::OcvTable::default_li_nmc().voltage_at_soc(source_soc);
    let pack_ocv = 96.0 * cell_ocv;
    let pack_resistance = 96.0 * 0.2;
    let source_capability_w = pack_ocv.powi(2) / (4.0 * pack_resistance) * 0.97;
    let expected_recharge_w = (source_capability_w - 1300.0).clamp(0.0, 1000.0);

    dwelling.step().expect("upstream island");
    assert_inline_input_power_and_balance(&dwelling, expected_recharge_w);
}

/// An upstream battery held at an explicit idle setpoint can form the island
/// but cannot follow additional load, so it offers no downstream recharge.
#[test]
fn bypass_recharge_waits_for_a_load_following_upstream_source() {
    let mut dwelling = empty_dwelling("bypass-commanded-upstream-source");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.9,
        None,
    );
    add_inline_recharge_ups(&mut dwelling);
    dwelling.apply_control(
        "WholeHome",
        ControlSignal::PowerSetpoint {
            active_power_w: 0.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
    form_upstream_island(&mut dwelling);

    let ups_w = equipment_active_power_w(&dwelling, "InlineUps");
    assert!(
        ups_w.abs() < 1.0,
        "a commanded upstream source must not promise recharge headroom, got {ups_w} W"
    );
}

/// A multi-bus bypass UPS with no explicit scope would couple the whole home
/// to the UPS; the roster rejects it before mutating state.
#[test]
fn multi_bus_bypass_ups_without_a_scope_is_rejected() {
    let mut dwelling = empty_dwelling("bypass-ups-no-scope");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    let mut cfg = battery_config(None, 5000.0, 0.6, None);
    cfg.bypass_mode = true;
    let mut config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    let before = dwelling.equipment().len();
    let err = dwelling
        .add_equipment(Box::new(bat))
        .expect_err("a multi-bus bypass UPS must declare its backed buses");
    assert!(
        err.to_string().contains("bypass") && err.to_string().contains("InlineUps"),
        "the error must name the bypass UPS, got: {err}"
    );
    assert_eq!(dwelling.equipment().len(), before);
}

/// When the UPS's pack hits its floor the backed bus drops cleanly to zero on
/// the following step: the load, standby and heater all stop together.
#[test]
fn bypass_ups_soc_exhaustion_drops_the_backed_bus_cleanly() {
    let mut dwelling = empty_dwelling("bypass-soc-exhaustion");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 300.0, BusId(1));
    let mut cfg = battery_config(Some(vec![BusId(1)]), 1000.0, 0.1001, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(0.0);
    cfg.min_soc = Some(0.1);
    let mut config =
        EquipmentConfig::from_typed("InlineUps".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add bypass battery");

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling
        .step()
        .expect("island formation drains the pack to its floor");
    // The pack is at its floor, so the next step opens the bypass switch.
    dwelling.step().expect("soc exhaustion step");

    assert!(
        !bus_entry(&dwelling, BusId(1)).energized,
        "the backed bus drops when the pack hits its floor"
    );
    assert_eq!(
        bus_entry(&dwelling, BusId(1)).voltage_pu,
        0.0,
        "the dropped bus is de-energized"
    );
    assert_eq!(
        dwelling.latest_env().grid.bus_energized_fraction(BusId(1)),
        0.0,
        "a dead bus has no energized portion of the step"
    );
    assert_eq!(
        delivered_load_w(&dwelling, "SubLoad"),
        0.0,
        "the dropped bus force-offs its load"
    );
}

/// A sub-bus whose own source is exhausted stays dead even while the main
/// bus is live on a different source: a plain (non-bypass) sub-bus never
/// silently couples to a live main bus.
#[test]
fn dead_sub_bus_source_does_not_couple_to_a_live_main_bus() {
    let mut dwelling = empty_dwelling("dead-sub-source-live-main");
    add_load(&mut dwelling, "MainLoad", 800.0, BusId::MAIN);
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.8,
        None,
    );
    // The sub-bus battery sits at its floor, so it cannot island the sub-bus.
    add_battery(
        &mut dwelling,
        "SubBattery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.1,
        None,
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    assert!(
        bus_entry(&dwelling, BusId::MAIN).energized,
        "the main bus is backed by its available source"
    );
    assert!(
        !bus_entry(&dwelling, BusId(1)).energized,
        "an exhausted sub-bus source leaves the sub-bus dead"
    );
    assert_eq!(bus_entry(&dwelling, BusId(1)).voltage_pu, 0.0);
    assert_eq!(
        delivered_load_w(&dwelling, "SubLoad"),
        0.0,
        "the dead sub-bus force-offs its load"
    );
}

/// On an immediate-transfer step a bypass UPS's AC auxiliaries run for the
/// bus's energized fraction, and its discharge target covers that same draw.
#[test]
fn immediate_transfer_scales_ups_auxiliaries_without_island_imbalance() {
    let mut dwelling = empty_dwelling("ups-standby-transfer");
    add_load(&mut dwelling, "CriticalLoad", 1000.0, BusId(1));

    let mut cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.5, None);
    cfg.bypass_mode = true;
    cfg.standby_power_w = Some(100.0);
    cfg.initial_cell_temp_c = Some(20.0);
    cfg.heater_power_w = Some(200.0);
    cfg.heater_threshold_c = Some(30.0);
    cfg.island_transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut config =
        EquipmentConfig::from_typed("Ups".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init bypass UPS");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add bypass UPS");

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the outage's transfer step");

    let standby = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ups")
        .and_then(|eq| eq.telemetry().get(tk::STANDBY_POWER_W))
        .expect("the UPS publishes its standby draw");
    let fraction = 1.0 - 20.0 / 60_000.0;
    let expected = 100.0 * fraction;
    assert!(
        (standby - expected).abs() < 1e-6,
        "the standby draw should scale to {expected} W, got {standby} W"
    );
    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ups")
        .and_then(|eq| eq.telemetry().get(tk::HEATER_POWER_W))
        .expect("the UPS publishes its cell heater draw");
    assert!(
        (heater - 200.0 * fraction).abs() < 1e-6,
        "the heater draw should scale to {} W, got {heater} W",
        200.0 * fraction
    );
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        telem.island_unserved_w.abs() < 1e-9 && telem.island_excess_w.abs() < 1e-9,
        "the UPS must cover exactly its scaled auxiliaries: unserved {} W, excess {} W",
        telem.island_unserved_w,
        telem.island_excess_w
    );
    let expected_unserved_j = 20.0 + (100.0 + 200.0) * (1.0 - fraction) * 60.0;
    assert!(
        (telem.switchover_unserved_energy_j - expected_unserved_j).abs() < 1e-9,
        "the load, standby, and heater interruptions must all book energy: expected \
         {expected_unserved_j} J, got {} J",
        telem.switchover_unserved_energy_j
    );
}

/// A non-ideal bypass path's conversion loss is also an interrupted load.
/// Its unserved energy comes from the downstream load's raw unserved
/// sideband, so the loss is neither dropped nor scaled by the fraction twice.
#[test]
fn immediate_bypass_books_the_conversion_loss_interruption() {
    let mut dwelling = empty_dwelling("bypass-loss-transfer-energy");
    add_load(&mut dwelling, "CriticalLoad", 1000.0, BusId(1));
    add_battery_with_island_transfer(
        &mut dwelling,
        "WholeHome",
        BusId::MAIN,
        None,
        5000.0,
        0.9,
        None,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );
    let mut cfg = battery_config(Some(vec![BusId(1)]), 5000.0, 0.8, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(0.8);
    cfg.bypass_charge_limit_w = Some(0.0);
    cfg.island_transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let config =
        EquipmentConfig::from_typed("Ups".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut ups = Battery::new(config.clone());
    ups.init(&config, &dwelling.latest_env().clone())
        .expect("init bypass UPS");
    dwelling.add_equipment(Box::new(ups)).expect("add UPS");

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("transfer step");

    // The 1000 W load loses 20 J. At 80% bypass efficiency its 250 W of
    // full-step conversion loss loses another 5 J over the same 20 ms.
    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.switchover_unserved_energy_j - 25.0).abs() < 1e-9,
        "load and conversion-loss interruptions must close to 25 J, got {} J",
        telem.switchover_unserved_energy_j
    );
}

/// A bypass UPS with an `Immediate` transfer and DC-coupled PV islands its
/// backed bus on the outage's first step: the downstream load is served for
/// the transfer fraction and its shortfall is the switchover-unserved
/// energy, while the DC harvest scales by the same fraction and any
/// unextracted harvest is curtailed rather than booked as unserved.
#[test]
fn immediate_bypass_hybrid_scales_its_harvest_and_never_books_it_as_unserved() {
    let mut dwelling = empty_dwelling("bypass-immediate-hybrid");
    add_load(&mut dwelling, "CriticalLoad", 1000.0, BusId(1));
    add_bypass_hybrid(
        &mut dwelling,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        4000.0,
        5000.0,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );
    set_full_sun(&mut dwelling);

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the outage's transfer step");

    let telem = dwelling.telemetry().expect("telemetry");
    // The load's shortfall is `1000 W * (20 / 60000) * 60 s = 20 J`; the
    // 4 kW DC harvest is a source, never unserved load.
    assert!(
        (telem.switchover_unserved_energy_j - 20.0).abs() < 1e-9,
        "the transfer books the load's shortfall, got {} J",
        telem.switchover_unserved_energy_j
    );
    let backed_bus = telem
        .bus_telemetry
        .iter()
        .find(|bus| bus.bus_id == BusId(1))
        .expect("the backed bus has telemetry");
    assert!(
        (backed_bus.switchover_unserved_energy_j - 20.0).abs() < 1e-9,
        "the backed bus owns the transfer shortfall, got {} J",
        backed_bus.switchover_unserved_energy_j
    );
    assert!(
        telem.island_unserved_w.abs() < 1e-9,
        "the UPS serves its backed load, got {} W unserved",
        telem.island_unserved_w
    );
    let fraction = 1.0 - 20.0 / 60_000.0;
    let served_load = delivered_load_w(&dwelling, "CriticalLoad");
    assert!(
        (served_load - 1000.0 * fraction).abs() < 1e-9,
        "the transfer step serves the energized fraction, got {served_load} W"
    );

    let ups = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ups")
        .expect("the hybrid UPS is registered");
    let extracted_dc_w = ups.telemetry().get(tk::DC_AVAILABLE_KW).unwrap();
    let full_harvest_w = extracted_dc_w / fraction;
    let transfer_curtailment_w = full_harvest_w - extracted_dc_w;
    let curtailment_w = ups.telemetry().get(tk::CURTAILMENT_KW).unwrap();
    assert!(extracted_dc_w > 0.0, "fixture: the array must harvest");
    assert!(
        (curtailment_w - transfer_curtailment_w).abs() < 1e-6,
        "the unextracted transfer-step harvest must be curtailed: expected \
         {transfer_curtailment_w} W, got {curtailment_w} W"
    );
}

#[test]
fn immediate_transfer_scales_the_hybrid_shared_inverter_limit() {
    let mut dwelling = empty_dwelling("immediate-hybrid-inverter-limit");
    add_load(&mut dwelling, "CriticalLoad", 2000.0, BusId(1));
    add_bypass_hybrid(
        &mut dwelling,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        4000.0,
        1000.0,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    set_full_sun(&mut dwelling);

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the half-energized transfer step");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 1e-9,
        "the 1 kW shared inverter delivers only 500 W during transfer, got {} W unserved",
        telem.island_unserved_w
    );
    assert!(
        (telem.switchover_unserved_energy_j - 60_000.0).abs() < 1e-6,
        "the de-energized half of the load is transfer-unserved, got {} J",
        telem.switchover_unserved_energy_j
    );
}

#[test]
fn immediate_transfer_scales_the_hybrid_operator_power_limit() {
    let mut dwelling = empty_dwelling("immediate-hybrid-operator-limit");
    add_load(&mut dwelling, "CriticalLoad", 2000.0, BusId(1));
    add_bypass_hybrid(
        &mut dwelling,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        4000.0,
        5000.0,
        IslandTransfer::immediate(30_000.0).expect("valid transfer"),
    );
    dwelling.step().expect("nominal step");
    dwelling.apply_control(
        "Ups",
        ControlSignal::PowerLimit {
            max_power_w: 1000.0,
            ramp_rate_w_per_s: None,
        },
    );
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the half-energized transfer step");

    let telem = dwelling.telemetry().expect("telemetry");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 1e-9,
        "the 1 kW operator limit permits only 500 W during transfer, got {} W unserved",
        telem.island_unserved_w
    );
}

#[test]
fn step_lag_outage_curtails_the_unextracted_hybrid_harvest() {
    let mut dwelling = empty_dwelling("step-lag-hybrid-curtailment");
    add_load(&mut dwelling, "CriticalLoad", 1000.0, BusId(1));
    add_bypass_hybrid(
        &mut dwelling,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        4000.0,
        5000.0,
        IslandTransfer::StepLag,
    );
    set_full_sun(&mut dwelling);

    dwelling.step().expect("nominal step");
    let full_harvest_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ups")
        .and_then(|eq| eq.telemetry().get(tk::DC_AVAILABLE_KW))
        .expect("the hybrid publishes its DC harvest");
    assert!(full_harvest_w > 0.0, "fixture: the array must harvest");

    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("the dead-bus outage step");
    let ups = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ups")
        .expect("the hybrid UPS is registered");
    assert_eq!(ups.telemetry().get(tk::DC_AVAILABLE_KW), Some(0.0));
    let curtailment_w = ups.telemetry().get(tk::CURTAILMENT_KW).unwrap();
    assert!(
        (curtailment_w - full_harvest_w).abs() < 1e-6,
        "a dead inverter must curtail the full harvest: expected {full_harvest_w} W, \
         got {curtailment_w} W"
    );
}

/// A nested bypass chain: a source backs BusId(2), a bypass UPS on BusId(2)
/// backs BusId(1), and loads sit on both. The topology resolves the chain
/// top-down (BusId(2) before BusId(1)), which descends in bus id, but the
/// published sub-bus state must stay ascending by bus id so every bus stays
/// addressable by `GridState::sub_bus`'s binary search.
#[test]
fn nested_bypass_chain_keeps_every_bus_addressable() {
    let mut dwelling = empty_dwelling("nested-bypass");
    add_load(&mut dwelling, "Load1", 500.0, BusId(1));
    add_load(&mut dwelling, "Load2", 500.0, BusId(2));
    add_battery(
        &mut dwelling,
        "Bus2Battery",
        BusId(2),
        Some(vec![BusId(2)]),
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "Ups",
        BusId(2),
        vec![BusId(1)],
        0.6,
        None,
        None,
    );

    dwelling.step().expect("nominal step");
    let env = dwelling.latest_env();
    let sub_bus_ids: Vec<u16> = env.grid.sub_buses.iter().map(|s| s.bus_id.0).collect();
    assert_eq!(
        sub_bus_ids,
        vec![1, 2],
        "the published sub-bus state is ascending by bus id"
    );
    assert!(
        env.grid.bus_energized(BusId(2)),
        "the source-fed bus stays addressable and energized"
    );
    assert!(
        env.grid.bus_energized(BusId(1)),
        "the bypass-fed bus stays addressable and energized"
    );
}

/// A bypass UPS whose AC input is a live isolated sub-bus (while MAIN is
/// unbacked and dead) must keep its downstream bus isolated from MAIN and
/// energized through pass-through, delivering the full downstream load with
/// zero unserved power.
#[test]
fn bypass_ups_on_isolated_sub_bus_keeps_downstream_bus_energized() {
    let mut dwelling = empty_dwelling("bypass-on-isolated-sub-bus");
    add_load(&mut dwelling, "Load1", 500.0, BusId(1));
    add_load(&mut dwelling, "Load2", 500.0, BusId(2));
    add_battery(
        &mut dwelling,
        "Bus1Battery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "Ups",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
    );

    form_upstream_island(&mut dwelling);

    let env = dwelling.latest_env();
    let sub2 = env.grid.sub_bus(BusId(2)).copied().expect("bus 2 state");
    assert!(
        sub2.isolated_from_main,
        "bus 2 is coupled to isolated bus 1, not dead MAIN: {sub2:?}"
    );
    assert!(
        env.grid.bus_energized(BusId(2)),
        "bus 2 must stay energized while bus 1 is live; state={sub2:?}, voltage={}",
        env.grid.bus_voltage_pu(BusId(2))
    );
    assert!(
        (env.grid.bus_voltage_pu(BusId(2)) - 1.0).abs() < 1e-9,
        "bus 2 must publish nominal island voltage, got {}",
        env.grid.bus_voltage_pu(BusId(2))
    );
    let telem = dwelling.telemetry().expect("telemetry");
    let load2_idx = telem
        .equipment_names
        .iter()
        .position(|n| n == "Load2")
        .expect("Load2 in telemetry");
    assert!(
        (telem.equipment_power_w[load2_idx] - 500.0).abs() < 1.0,
        "Load2 must be served through the live pass-through, got {} W",
        telem.equipment_power_w[load2_idx]
    );
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the 5000 W upstream battery must cover both 500 W loads with zero unserved, got {} W",
        telem.island_unserved_w
    );
}

/// An immediate upstream island's transfer fraction passes through a nested
/// bypass even when that downstream UPS uses StepLag. The downstream bus is
/// isolated from dead MAIN and serves exactly the same fraction as its input.
#[test]
fn nested_bypass_propagates_immediate_transfer_from_isolated_input() {
    let mut dwelling = empty_dwelling("nested-bypass-immediate-transfer");
    add_load(&mut dwelling, "Load1", 500.0, BusId(1));
    add_load(&mut dwelling, "Load2", 500.0, BusId(2));
    add_battery_with_island_transfer(
        &mut dwelling,
        "Bus1Battery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );
    add_bypass_battery(
        &mut dwelling,
        "Ups",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("immediate transfer step");

    let expected_fraction = 1.0 - 20.0 / 60_000.0;
    let env = dwelling.latest_env();
    let input = env.grid.sub_bus(BusId(1)).expect("bus 1 state");
    let output = env.grid.sub_bus(BusId(2)).expect("bus 2 state");
    assert!(input.isolated_from_main && output.isolated_from_main);
    assert!((input.energized_fraction - expected_fraction).abs() < 1e-12);
    assert!(
        (output.energized_fraction - expected_fraction).abs() < 1e-12,
        "the output must inherit the isolated input's transfer fraction, got {output:?}"
    );
    assert!(env.grid.bus_energized(BusId(2)));
    assert!((env.grid.bus_voltage_pu(BusId(2)) - 1.0).abs() < 1e-12);

    let telem = dwelling.telemetry().expect("telemetry");
    let load2_idx = telem
        .equipment_names
        .iter()
        .position(|n| n == "Load2")
        .expect("Load2 in telemetry");
    assert!(
        (telem.equipment_power_w[load2_idx] - 500.0 * expected_fraction).abs() < 1e-6,
        "Load2 must be served for the inherited fraction, got {} W",
        telem.equipment_power_w[load2_idx]
    );
    assert!(
        (telem.switchover_unserved_energy_j - 20.0).abs() < 1e-6,
        "two 500 W loads interrupted for 20 ms each book 10 J, got {} J",
        telem.switchover_unserved_energy_j
    );
    assert!(telem.island_unserved_w.abs() < 1e-6);

    dwelling.step().expect("formed island step");
    assert_eq!(
        dwelling.latest_env().grid.bus_energized_fraction(BusId(2)),
        1.0
    );
    assert!((delivered_load_w(&dwelling, "Load2") - 500.0).abs() < 1e-6);
}

/// Descending-id variant of `bypass_ups_on_isolated_sub_bus_keeps_downstream_bus_energized`:
/// `Bus2Battery` islands `BusId(2)` while `Ups` passes `BusId(2)` through to
/// `BusId(1)` with MAIN dead.
#[test]
fn nested_bypass_descending_bus_ids_keeps_downstream_bus_energized() {
    let mut dwelling = empty_dwelling("nested-bypass-descending-outage");
    add_load(&mut dwelling, "Load1", 500.0, BusId(1));
    add_load(&mut dwelling, "Load2", 500.0, BusId(2));
    add_battery(
        &mut dwelling,
        "Bus2Battery",
        BusId(2),
        Some(vec![BusId(2)]),
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "Ups",
        BusId(2),
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
    );

    form_upstream_island(&mut dwelling);

    let env = dwelling.latest_env();
    let sub1 = env.grid.sub_bus(BusId(1)).copied().expect("bus 1 state");
    assert!(
        sub1.isolated_from_main,
        "bus 1 is coupled to isolated bus 2, not dead MAIN: {sub1:?}"
    );
    assert!(
        env.grid.bus_energized(BusId(1)),
        "bus 1 must stay energized while bus 2 is live; state={sub1:?}, voltage={}",
        env.grid.bus_voltage_pu(BusId(1))
    );
    let telem = dwelling.telemetry().expect("telemetry");
    let load1_idx = telem
        .equipment_names
        .iter()
        .position(|n| n == "Load1")
        .expect("Load1 in telemetry");
    assert!(
        (telem.equipment_power_w[load1_idx] - 500.0).abs() < 1.0,
        "Load1 must be served through the live pass-through, got {} W",
        telem.equipment_power_w[load1_idx]
    );
    assert!(
        telem.island_unserved_w.abs() < 1.0,
        "the 5000 W upstream battery must cover both 500 W loads with zero unserved, got {} W",
        telem.island_unserved_w
    );
}

/// Two inline bypass UPSes wired to MAIN with no whole-home source open
/// their transfer switches on outage and form electrically disjoint output
/// islands. The empty island's UPS must not discharge to cover the loaded
/// island's shortfall, and the shortfall must appear in `island_unserved_w`.
#[test]
fn parallel_bypass_ups_on_dead_main_form_disjoint_islands() {
    let mut dwelling = empty_dwelling("parallel-bypass-disjoint-islands");
    add_load(&mut dwelling, "Load2", 600.0, BusId(2));

    let add_ups =
        |dwelling: &mut Dwelling, name: &str, backed: Vec<BusId>, max_discharge_w: f64| {
            let mut cfg = battery_config(Some(backed), max_discharge_w, 0.6, None);
            cfg.bypass_mode = true;
            cfg.island_transfer = IslandTransfer::StepLag;
            let mut config =
                EquipmentConfig::from_typed(name.to_string(), "Battery".to_string(), cfg).unwrap();
            config.electrical_bus_id = BusId::MAIN;
            let env = dwelling.latest_env().clone();
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &env).expect("init bypass Battery");
            dwelling
                .add_equipment(Box::new(bat))
                .expect("add_equipment must succeed");
        };
    add_ups(&mut dwelling, "UpsA", vec![BusId(2)], 100.0);
    add_ups(&mut dwelling, "UpsB", vec![BusId(3)], 5000.0);

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");
    dwelling.step().expect("steady island step");

    let env = dwelling.latest_env();
    for bus in [BusId(2), BusId(3)] {
        assert!(
            env.grid.bus_energized(bus),
            "backed sub-bus {bus} must stay energized by its own UPS"
        );
        assert!(
            env.grid
                .sub_bus(bus)
                .is_some_and(|state| state.isolated_from_main),
            "backed sub-bus {bus} must be isolated from dead MAIN"
        );
    }

    let telem = dwelling.telemetry().expect("telemetry");
    let ups_b_w = equipment_active_power_w(&dwelling, "UpsB");
    assert!(
        (telem.island_unserved_w - 500.0).abs() < 10.0,
        "the bus-2 island's 500 W shortfall must be reported, got {} W",
        telem.island_unserved_w
    );
    assert!(
        telem.island_excess_w.abs() < 10.0,
        "neither disjoint island carries excess generation, got {} W",
        telem.island_excess_w
    );
    assert!(
        ups_b_w.abs() < 10.0,
        "the empty bus-3 island's UPS must not discharge to cover bus 2, got {ups_b_w} W"
    );
}

/// In a two-deep inline bypass chain (`UpsOuter` on MAIN backing bus 1,
/// `UpsInner` on bus 1 backing bus 2), bus 2's load physically passes
/// through `UpsOuter`'s bypass path. Exceeding `UpsOuter`'s declared
/// `pass_through_limit_w` must fail closed before `UpsOuter` commits storage.
#[test]
fn nested_bypass_chain_rates_outer_ups_on_transitive_downstream_load() {
    let mut dwelling = empty_dwelling("nested-bypass-transitive-rating");
    add_load(&mut dwelling, "Load2", 2000.0, BusId(2));
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1)],
        0.5,
        Some(1000.0),
        Some(1000.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(1),
        vec![BusId(2)],
        0.5,
        None,
        Some(0.0),
    );

    let outer_soc_before = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsOuter")
        .and_then(|eq| eq.telemetry().get(tk::SOC))
        .expect("UpsOuter initial SOC");

    let result = dwelling.step();
    assert!(
        result.is_err(),
        "the 2000 W transitive downstream load exceeds UpsOuter's 1000 W pass_through_limit_w \
         and must fail closed"
    );
    let err = result.expect_err("already asserted");
    assert!(
        err.to_string().contains("pass_through_limit"),
        "the overload error must name pass_through_limit, got: {err}"
    );
    let outer_soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsOuter")
        .and_then(|eq| eq.telemetry().get(tk::SOC))
        .expect("UpsOuter post-failure SOC");
    assert_eq!(
        outer_soc_after, outer_soc_before,
        "pass-through overload must fail before UpsOuter commits storage"
    );
}

/// The outer UPS's pass-through conversion loss is booked on the whole
/// transitive downstream load, not just its direct backed buses: a load on a
/// bus two bypass hops downstream still passes through the outer switch.
#[test]
fn nested_bypass_chain_books_outer_conversion_loss_on_transitive_load() {
    let mut dwelling = empty_dwelling("nested-bypass-transitive-loss");
    add_load(&mut dwelling, "Load2", 1000.0, BusId(2));
    add_bypass_battery_with_island_transfer(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
        Some(0.9),
        IslandTransfer::StepLag,
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility-up step");
    // The 1000 W on bus 2 passes through the ideal UpsInner and the 0.9
    // efficient UpsOuter, so the outer UPS books 1000 * (1/0.9 - 1) W on its
    // input bus. Only the transitive load produces that loss; the direct
    // bus-1 load is zero.
    let telem = dwelling.telemetry().expect("telemetry");
    let expected_w = 1000.0 / 0.9;
    assert!(
        (telem.grid_interchange_w - expected_w).abs() < 2.0,
        "the outer UPS must book its transitive pass-through conversion loss, got {} W, \
         expected {expected_w} W",
        telem.grid_interchange_w
    );
}

/// The outer UPS's interrupted-transfer conversion loss is booked on the
/// transitively interrupted downstream load, so the unserved sideband of a
/// load two bypass hops downstream still produces the outer switch's loss.
#[test]
fn nested_bypass_chain_books_outer_unserved_loss_on_transitive_load() {
    let mut dwelling = empty_dwelling("nested-bypass-transitive-unserved");
    add_load(&mut dwelling, "Load3", 500.0, BusId(3));
    add_battery_with_island_transfer(
        &mut dwelling,
        "Bus1Battery",
        BusId(1),
        Some(vec![BusId(1)]),
        5000.0,
        0.6,
        None,
        IslandTransfer::immediate(20.0).expect("valid transfer"),
    );
    add_bypass_battery_with_island_transfer(
        &mut dwelling,
        "UpsOuter",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
        Some(0.9),
        IslandTransfer::StepLag,
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(2),
        vec![BusId(3)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("immediate transfer step");

    // Load3's 500 W is interrupted for 20 ms: 10 J. The outer UPS's 0.9
    // efficient switch adds (1/0.9 - 1) of that interrupted energy as its own
    // conversion loss, so the total is 10 / 0.9 J. A direct-only unserved sum
    // would read 10 J.
    let telem = dwelling.telemetry().expect("telemetry");
    let expected_j = 10.0 / 0.9;
    assert!(
        (telem.switchover_unserved_energy_j - expected_j).abs() < 0.05,
        "the outer UPS must book its transitive interrupted-transfer loss, got {} J, \
         expected {expected_j} J",
        telem.switchover_unserved_energy_j
    );
}

/// A checkpoint's per-component imbalance is derived from the restored solver
/// per-bus state, so restoring a checkpoint whose component array is in a
/// foreign order still lands each component's values in its canonical slot
/// rather than swapping them.
#[test]
fn checkpoint_restore_canonicalizes_component_imbalance_order() {
    let build = || {
        let mut dwelling = empty_dwelling("restore-component-order");
        // Bus 1: 600 W load behind a 100 W battery -> 500 W unserved.
        add_load(&mut dwelling, "SubLoad1", 600.0, BusId(1));
        add_battery(
            &mut dwelling,
            "SubBattery1",
            BusId(1),
            Some(vec![BusId(1)]),
            100.0,
            0.6,
            None,
        );
        // Bus 2: no load, battery commanded to discharge 300 W -> 300 W excess.
        add_battery(
            &mut dwelling,
            "SubBattery2",
            BusId(2),
            Some(vec![BusId(2)]),
            5000.0,
            0.6,
            None,
        );
        dwelling.apply_control(
            "SubBattery2",
            ControlSignal::PowerSetpoint {
                active_power_w: -300.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );
        dwelling.step().expect("nominal step");
        dwelling.set_grid_voltage(0.0).expect("outage");
        dwelling.step().expect("outage first step");
        dwelling.step().expect("island formation");
        dwelling
    };

    let donor = build();
    let mut checkpoint = donor.save_checkpoint().expect("save checkpoint");
    // Canonical components are [MAIN, BusId(1), BusId(2)]. Swap the two
    // sub-bus entries to a foreign order; the aggregate sums are unchanged,
    // so the checkpoint still validates.
    assert_eq!(
        checkpoint.electrical.island_components.len(),
        3,
        "MAIN plus two sub-bus components"
    );
    checkpoint.electrical.island_components.swap(1, 2);

    let mut restored = build();
    restored
        .load_checkpoint(checkpoint)
        .expect("restore the foreign-ordered checkpoint");
    let canonical = restored.save_checkpoint().expect("re-save");
    assert!(
        (canonical.electrical.island_components[1].island_unserved_w - 500.0).abs() < 10.0,
        "bus 1's 500 W shortfall must stay in slot 1, got {}",
        canonical.electrical.island_components[1].island_unserved_w
    );
    assert!(
        (canonical.electrical.island_components[2].island_excess_w - 300.0).abs() < 10.0,
        "bus 2's 300 W surplus must stay in slot 2, got {}",
        canonical.electrical.island_components[2].island_excess_w
    );
}

/// Removing one sub-bus island source after recording starts must not shift
/// a surviving island's unserved or excess power into the removed island's
/// frozen output columns.
#[test]
fn removing_first_sub_bus_source_preserves_surviving_component_columns() {
    let mut dwelling = empty_dwelling_with_report("stable-component-columns-after-removal", 0);
    // Bus 1: 600 W load behind a 100 W battery -> 500 W unserved.
    add_load(&mut dwelling, "SubLoad1", 600.0, BusId(1));
    add_battery(
        &mut dwelling,
        "SubBattery1",
        BusId(1),
        Some(vec![BusId(1)]),
        100.0,
        0.6,
        None,
    );
    // Bus 2: no load, battery commanded to discharge 300 W -> 300 W excess.
    add_battery(
        &mut dwelling,
        "SubBattery2",
        BusId(2),
        Some(vec![BusId(2)]),
        5000.0,
        0.6,
        None,
    );
    dwelling.apply_control(
        "SubBattery2",
        ControlSignal::PowerSetpoint {
            active_power_w: -300.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("island formation");

    dwelling
        .remove_equipment("SubBattery1")
        .expect("remove first sub-bus source");
    dwelling.step().expect("post-removal island step");

    let result = dwelling.finish().expect("finish");
    let batches = result.reports[0].batches();
    let batch = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");
    let c1_unserved = recorded_column(&batch, "Island Component 1 Unserved Power (W)");
    let c1_excess = recorded_column(&batch, "Island Component 1 Excess Power (W)");
    let c2_unserved = recorded_column(&batch, "Island Component 2 Unserved Power (W)");
    let c2_excess = recorded_column(&batch, "Island Component 2 Excess Power (W)");
    let before = c1_unserved.len() - 2;
    let after = c1_unserved.len() - 1;

    assert!(
        (c1_unserved[before] - 500.0).abs() < 10.0,
        "component 1 carried bus 1's 500 W shortfall before removal, got {}",
        c1_unserved[before]
    );
    assert!(
        c1_excess[before].abs() < 10.0,
        "component 1 carried no excess before removal, got {}",
        c1_excess[before]
    );
    assert!(
        (c2_excess[before] - 300.0).abs() < 10.0,
        "component 2 carried bus 2's 300 W surplus before removal, got {}",
        c2_excess[before]
    );
    assert!(
        c1_unserved[after].abs() < 10.0 && c1_excess[after].abs() < 10.0,
        "component 1 is bus 1's (now dead) component and must record 0/0 after removal, \
         got unserved={} excess={}",
        c1_unserved[after],
        c1_excess[after]
    );
    assert!(
        c2_unserved[after].abs() < 10.0 && (c2_excess[after] - 300.0).abs() < 10.0,
        "component 2 is bus 2's surviving component and must retain its 300 W surplus, \
         got unserved={} excess={}",
        c2_unserved[after],
        c2_excess[after]
    );
}

/// Declaring the downstream UPS before its overlapping upstream wrapper
/// must not flatten the backing chain. When the outer UPS has no stored
/// energy, the inner UPS still islands its output through its own source.
#[test]
fn reversed_nested_bypass_declaration_preserves_downstream_islanding() {
    let mut dwelling = empty_dwelling("reversed-nested-bypass-declaration");
    add_load(&mut dwelling, "Load1", 500.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(2),
        vec![BusId(1)],
        0.8,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1), BusId(2)],
        0.0,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("inner UPS island");

    assert!(
        (delivered_load_w(&dwelling, "Load1") - 500.0).abs() < 1.0,
        "the available inner UPS must serve its load when declared first, got {} W",
        delivered_load_w(&dwelling, "Load1")
    );
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .island_unserved_w
            .abs()
            < 1.0,
        "the inner island must not inherit the empty outer UPS's shortfall"
    );
}

/// Removing a nested bypass source must not re-key the surviving outer
/// component onto the removed component's frozen output columns when the
/// outer source's direct scope contains both buses.
#[test]
fn removing_nested_bypass_source_preserves_coupled_component_columns() {
    let mut dwelling = empty_dwelling_with_report("nested-bypass-stable-component-columns", 0);
    add_load(&mut dwelling, "Load1", 6000.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1), BusId(2)],
        0.6,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(2),
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("nominal step");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("coupled island formation");
    dwelling
        .remove_equipment("UpsInner")
        .expect("remove nested bypass source");
    dwelling.step().expect("post-removal island step");

    let result = dwelling.finish().expect("finish");
    let batches = result.reports[0].batches();
    let batch = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");
    let c1 = recorded_column(&batch, "Island Component 1 Unserved Power (W)");
    let c2 = recorded_column(&batch, "Island Component 2 Unserved Power (W)");
    let before = c1.len() - 2;
    let after = c1.len() - 1;
    assert!(c1[before].abs() < 10.0);
    assert!(
        (c2[before] - 1000.0).abs() < 10.0,
        "the coupled outer component owns the shortfall before removal, got {}",
        c2[before]
    );
    assert!(
        c1[after].abs() < 10.0 && (c2[after] - 1000.0).abs() < 10.0,
        "the surviving outer component must retain its column after removal, got \
         component1={} component2={}",
        c1[after],
        c2[after]
    );
}

/// The shared-inverter hybrid step consumes the same coordinator-supplied
/// transitive downstream load as the AC-coupled step. A load two bypass hops
/// downstream therefore appears in the outer hybrid UPS's pass-through
/// telemetry rather than disappearing from its direct-bus-only fallback.
#[test]
fn nested_bypass_hybrid_reports_transitive_pass_through_load() {
    let mut dwelling = empty_dwelling("nested-bypass-hybrid-pass-through");
    add_load(&mut dwelling, "Load2", 1000.0, BusId(2));
    add_bypass_hybrid(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1)],
        1000.0,
        5000.0,
        IslandTransfer::StepLag,
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility-up step");
    let outer = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "UpsOuter")
        .expect("outer hybrid UPS");
    assert!(
        (outer
            .telemetry()
            .get(tk::PASS_THROUGH_POWER_KW)
            .unwrap_or(-1.0)
            - 1000.0)
            .abs()
            < 1e-6,
        "the outer hybrid must report the transitive 1000 W load, got {:?}",
        outer.telemetry().get(tk::PASS_THROUGH_POWER_KW)
    );
}

/// Removing an upstream bypass UPS must sever its retained coupling before a
/// checkpoint: the surviving downstream UPS owns its own component even when
/// the departed source's bus remains declared as the downstream unit's input.
#[test]
fn removing_upstream_bypass_severs_retained_coupling_before_checkpoint() {
    let mut dwelling = empty_dwelling("remove-upstream-bypass-before-checkpoint");
    add_load(&mut dwelling, "Load1", 6000.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1), BusId(2)],
        0.6,
        None,
        Some(0.0),
    );
    let mut cfg = battery_config(Some(vec![BusId(1)]), 100.0, 0.6, None);
    cfg.bypass_mode = true;
    let mut config =
        EquipmentConfig::from_typed("UpsInner".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId(2);
    let env = dwelling.latest_env().clone();
    let mut inner = Battery::new(config.clone());
    inner.init(&config, &env).expect("init inner UPS");
    dwelling
        .add_equipment(Box::new(inner))
        .expect("add inner UPS");

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("coupled island");
    dwelling
        .remove_equipment("UpsOuter")
        .expect("remove upstream UPS");

    let checkpoint = dwelling
        .save_checkpoint()
        .expect("checkpoint after removal");
    assert_eq!(checkpoint.electrical.island_components.len(), 2);
    assert!(
        checkpoint.electrical.island_components[0]
            .island_unserved_w
            .abs()
            < 1.0,
        "the departed coupling must not move the retained shortfall into MAIN's component: {}",
        checkpoint.electrical.island_components[0].island_unserved_w
    );
    assert!(
        (checkpoint.electrical.island_components[1].island_unserved_w - 1000.0).abs() < 1.0,
        "the surviving inner component must retain the 1000 W shortfall: {}",
        checkpoint.electrical.island_components[1].island_unserved_w
    );
    let bus1 = checkpoint
        .electrical
        .buses
        .iter()
        .find(|bus| bus.bus_id == BusId(1))
        .expect("bus 1 remains declared");
    assert_eq!(
        bus1.component_idx,
        Some(1),
        "bus 1 must belong to the surviving inner UPS's canonical component, not the departed \
         coupling's MAIN component"
    );
}

/// Removing an upstream source must not leave a downstream bus energized by
/// pass-through when its own surviving UPS has no usable charge.
#[test]
fn removing_upstream_bypass_drops_pass_through_without_a_live_downstream_source() {
    let mut dwelling = empty_dwelling("remove-upstream-with-empty-downstream");
    add_load(&mut dwelling, "Load1", 6000.0, BusId(1));
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1), BusId(2)],
        0.6,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(2),
        vec![BusId(1)],
        0.0,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling
        .step()
        .expect("outer island supplies the inner bypass");
    assert!(dwelling.latest_env().grid.bus_energized(BusId(1)));

    dwelling
        .remove_equipment("UpsOuter")
        .expect("remove the only usable upstream source");

    assert!(
        !dwelling.latest_env().grid.bus_energized(BusId(1)),
        "the empty inner UPS must not retain the departed outer UPS's pass-through energization"
    );
    let checkpoint = dwelling
        .save_checkpoint()
        .expect("checkpoint after upstream removal");
    let bus1 = checkpoint
        .electrical
        .grid
        .sub_buses
        .iter()
        .find(|sub| sub.bus_id == BusId(1))
        .expect("bus 1 remains declared");
    assert_eq!(bus1.island_bus_voltage_pu, None);
    assert_eq!(bus1.energized_fraction, 0.0);
    assert!(bus1.isolated_from_main);
    assert!(
        checkpoint
            .electrical
            .island_components
            .iter()
            .all(|component| component.island_unserved_w == 0.0),
        "a dead downstream island has no live island imbalance"
    );
}

/// Removing the last main-bus island source must end MAIN's retained island
/// claim immediately, so a checkpoint taken before the next step cannot resume
/// a bus that nothing backs.
#[test]
fn removing_last_main_island_source_de_energizes_main_before_checkpoint() {
    let mut dwelling = empty_dwelling("remove-last-main-source-before-checkpoint");
    add_load(&mut dwelling, "MainLoad", 6000.0, BusId::MAIN);
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("main island");
    assert!(dwelling.latest_env().grid.bus_energized(BusId::MAIN));
    assert!((dwelling.telemetry().expect("telemetry").island_unserved_w - 1000.0).abs() < 1.0);

    dwelling
        .remove_equipment("MainBattery")
        .expect("remove the only main-bus source");

    let checkpoint = dwelling
        .save_checkpoint()
        .expect("checkpoint after removal");
    assert_eq!(checkpoint.electrical.grid.island_bus_voltage_pu, None);
    assert_eq!(checkpoint.electrical.grid.main_energized_fraction, 0.0);
    assert!(
        !dwelling.latest_env().grid.bus_energized(BusId::MAIN),
        "the departed source must not leave MAIN energized"
    );
    assert_eq!(checkpoint.electrical.island_components.len(), 1);
    assert_eq!(
        checkpoint.electrical.island_components[0].island_unserved_w, 0.0,
        "a dead MAIN has no live island imbalance"
    );

    dwelling
        .load_checkpoint(checkpoint)
        .expect("restore after removal");
    assert!(
        !dwelling.latest_env().grid.bus_energized(BusId::MAIN),
        "restoring the checkpoint must not resurrect the departed source's island"
    );
    assert_eq!(
        dwelling.telemetry().expect("telemetry").island_unserved_w,
        0.0
    );
}

/// Removing the source feeding a MAIN-coupled bypass UPS must transfer its
/// retained pass-through state to its own available island before checkpointing.
#[test]
fn removing_main_source_preserves_available_bypass_island_before_checkpoint() {
    let mut dwelling = empty_dwelling("remove-main-source-with-available-bypass");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(1));
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "Ups",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("main island feeds the bypass");
    assert!(dwelling.latest_env().grid.bus_energized(BusId::MAIN));
    assert!(dwelling.latest_env().grid.bus_energized(BusId(1)));
    assert!(
        !dwelling
            .latest_env()
            .grid
            .sub_bus(BusId(1))
            .expect("bus 1")
            .isolated_from_main
    );

    dwelling
        .remove_equipment("MainBattery")
        .expect("remove the bypass UPS's upstream source");
    assert!(!dwelling.latest_env().grid.bus_energized(BusId::MAIN));
    assert!(
        dwelling.latest_env().grid.bus_energized(BusId(1)),
        "the charged UPS must retain its bus as an island after pass-through ends"
    );

    let checkpoint = dwelling.save_checkpoint().expect("checkpoint");
    let bus1 = checkpoint
        .electrical
        .grid
        .sub_buses
        .iter()
        .find(|sub| sub.bus_id == BusId(1))
        .expect("bus 1 checkpoint");
    assert!(bus1.isolated_from_main);
    assert_eq!(bus1.island_bus_voltage_pu, Some(1.0));
    dwelling.load_checkpoint(checkpoint).expect("restore");
    assert!(dwelling.latest_env().grid.bus_energized(BusId(1)));
    dwelling.step().expect("post-restore island step");
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .island_unserved_w
            .abs()
            < 1e-6
    );
}

/// Removing a MAIN source must propagate an upstream bypass island's changed
/// coupling through the rest of a live nested chain before checkpointing.
#[test]
fn removing_main_source_preserves_nested_bypass_islands_before_checkpoint() {
    let mut dwelling = empty_dwelling("remove-main-source-with-nested-bypasses");
    add_load(&mut dwelling, "SubLoad", 500.0, BusId(2));
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsOuter",
        BusId::MAIN,
        vec![BusId(1)],
        0.6,
        None,
        Some(0.0),
    );
    add_bypass_battery(
        &mut dwelling,
        "UpsInner",
        BusId(1),
        vec![BusId(2)],
        0.6,
        None,
        Some(0.0),
    );

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling
        .step()
        .expect("main island feeds the nested bypasses");
    for bus in [BusId::MAIN, BusId(1), BusId(2)] {
        assert!(dwelling.latest_env().grid.bus_energized(bus));
    }

    dwelling
        .remove_equipment("MainBattery")
        .expect("remove the nested bypass chain's MAIN source");
    assert!(!dwelling.latest_env().grid.bus_energized(BusId::MAIN));
    for bus in [BusId(1), BusId(2)] {
        assert!(
            dwelling.latest_env().grid.bus_energized(bus),
            "the live upstream island must keep nested bus {bus} energized"
        );
        assert!(
            dwelling
                .latest_env()
                .grid
                .sub_bus(bus)
                .expect("nested bus")
                .isolated_from_main,
            "nested bus {bus} must inherit the upstream island's isolation"
        );
    }

    let checkpoint = dwelling.save_checkpoint().expect("checkpoint");
    dwelling.load_checkpoint(checkpoint).expect("restore");
    assert!(dwelling.latest_env().grid.bus_energized(BusId(2)));
    dwelling.step().expect("post-restore island step");
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .island_unserved_w
            .abs()
            < 1e-6
    );
}

/// Removing the last *available* main-bus source must end the retained island
/// even when an empty source still occupies a main-source topology slot.
#[test]
fn removing_last_available_main_island_source_de_energizes_main_before_checkpoint() {
    let mut dwelling = empty_dwelling("remove-last-available-main-source-before-checkpoint");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    add_battery(
        &mut dwelling,
        "EmptyMainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.0,
        None,
    );
    add_battery(
        &mut dwelling,
        "ChargedMainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("main island");
    assert!(dwelling.latest_env().grid.bus_energized(BusId::MAIN));

    dwelling
        .remove_equipment("ChargedMainBattery")
        .expect("remove the only available main source");

    assert!(
        !dwelling.latest_env().grid.bus_energized(BusId::MAIN),
        "the empty survivor must not retain the departed source's island"
    );
    let checkpoint = dwelling
        .save_checkpoint()
        .expect("checkpoint after removal");
    assert_eq!(checkpoint.electrical.grid.island_bus_voltage_pu, None);
    assert_eq!(checkpoint.electrical.grid.main_energized_fraction, 0.0);
}

/// A roster edit that leaves a bus's energization contract alone must not
/// collapse its retained island: ordinary depletion keeps the documented
/// one-step lag, so the bus falls on the next step, not at the edit.
#[test]
fn unrelated_roster_edit_keeps_the_depleted_island_until_the_next_step() {
    let mut dwelling = empty_dwelling("depleted-island-unrelated-edit");
    add_load(&mut dwelling, "SubLoad", 300.0, BusId(1));
    let mut cfg = battery_config(Some(vec![BusId(1)]), 1000.0, 0.1001, None);
    cfg.bypass_mode = true;
    cfg.bypass_efficiency = Some(1.0);
    cfg.bypass_charge_limit_w = Some(0.0);
    cfg.min_soc = Some(0.1);
    let mut config =
        EquipmentConfig::from_typed("Ups".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init ups");
    dwelling.add_equipment(Box::new(bat)).expect("add ups");

    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling
        .step()
        .expect("island formation drains the pack to its floor");
    assert!(
        bus_entry(&dwelling, BusId(1)).energized,
        "the formation step leaves the island energized"
    );

    // An unrelated load join changes no bus's energization contract.
    add_load(&mut dwelling, "ExtraSubLoad", 100.0, BusId(1));
    assert!(
        bus_entry(&dwelling, BusId(1)).energized,
        "an unrelated roster edit must keep the retained island (the depletion lag)"
    );

    dwelling
        .step()
        .expect("the next step collapses the depleted island");
    assert!(
        !bus_entry(&dwelling, BusId(1)).energized,
        "the island collapses on the step after availability ends"
    );
}

/// Removing a redundant main source that contributes nothing (an empty pack
/// beside a charged one) must not clear a MAIN island a surviving source still
/// holds: the reconciliation clears only a bus whose changed chain no surviving
/// source energizes.
#[test]
fn removing_a_redundant_empty_main_source_keeps_the_available_island() {
    let mut dwelling = empty_dwelling("redundant-empty-main-source");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    add_battery(
        &mut dwelling,
        "EmptyMain",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.0,
        None,
    );
    add_battery(
        &mut dwelling,
        "ChargedMain",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("main island");
    assert!(dwelling.latest_env().grid.bus_energized(BusId::MAIN));

    dwelling
        .remove_equipment("EmptyMain")
        .expect("remove the redundant empty source");
    assert!(
        dwelling.latest_env().grid.bus_energized(BusId::MAIN),
        "a surviving available source must keep the island up"
    );
}

/// Replacing the only available main source with an empty one is a
/// source-identity change: the reconciliation must clear the island the
/// departed source held, even though the topology still lists a main source.
#[test]
fn replacing_the_available_main_source_with_an_empty_one_collapses_the_island() {
    let mut dwelling = empty_dwelling("replace-main-source-with-empty");
    add_load(&mut dwelling, "MainLoad", 500.0, BusId::MAIN);
    add_battery(
        &mut dwelling,
        "MainBattery",
        BusId::MAIN,
        Some(vec![BusId::MAIN]),
        5000.0,
        0.6,
        None,
    );
    dwelling.step().expect("utility up");
    dwelling.set_grid_voltage(0.0).expect("outage");
    dwelling.step().expect("outage first step");
    dwelling.step().expect("main island");
    assert!(dwelling.latest_env().grid.bus_energized(BusId::MAIN));

    let cfg = battery_config(Some(vec![BusId::MAIN]), 5000.0, 0.0, None);
    let mut config =
        EquipmentConfig::from_typed("MainBattery".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = BusId::MAIN;
    let env = dwelling.latest_env().clone();
    let mut battery = Battery::new(config.clone());
    battery.init(&config, &env).expect("init Battery");
    dwelling
        .replace_equipment("MainBattery", Box::new(battery))
        .expect("replace the charged source with an empty one");
    assert!(
        !dwelling.latest_env().grid.bus_energized(BusId::MAIN),
        "an empty replacement must not inherit the departed source's island"
    );
}
