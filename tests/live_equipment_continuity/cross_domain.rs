//! Continuity cases that span several equipment domains at once.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::StateTransferPolicy;
use hares_types::{ControlSignal, EndUse, FuelType, telemetry_keys as tk};
use serde_json::json;

use crate::common;
use crate::helpers::{
    battery_spec, clothes_dryer_spec, cooking_range_spec, electric_vehicle_spec, equipment_by_name,
    gas_furnace_name, portable_heater_spec, step_until_appliance_active,
};
use crate::live_equipment_fixture::{base_config_with, base_fixture};

/// A combined mid-run retrofit: an active cooking range and clothes dryer,
/// a water heater, a battery, and an EV all transfer state under Preserve; a
/// second EV and a portable resistance heater join mid-run; the portable
/// heater runs beside an active central furnace and open operable windows
/// while the metrics calculator closes the newly introduced end uses and keeps
/// the end-use sum equal to net energy.
#[test]
fn mid_run_preserved_retrofits_and_portable_heater_evolve_metrics_with_hvac_and_windows() {
    let mut config = base_config_with(
        &base_fixture(),
        Duration::hours(8),
        Some(json!({
            "natural_ventilation": {
                "mode": "forced_open",
                "open_fraction": 1.0,
                "close_on_hvac": false
            }
        })),
    );
    config.settings.sim_config.metrics = true;
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    let range_target = "Cooking Range";
    let mut range_donor = cooking_range_spec(range_target, FuelType::Gas, 1_500.0);
    range_donor
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec(range_target, range_donor)
        .expect("the gas cooking range joins");
    step_until_appliance_active(&mut dwelling, range_target, tk::STATE);
    dwelling.step().expect("the active range advances a step");

    let dryer_target = "Clothes Dryer";
    let mut dryer_donor = clothes_dryer_spec(dryer_target, FuelType::Gas, 2_500.0);
    dryer_donor
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec(dryer_target, dryer_donor)
        .expect("the gas clothes dryer joins");
    step_until_appliance_active(&mut dwelling, dryer_target, tk::CYCLE_PHASE);
    dwelling.step().expect("the active dryer advances a step");

    // The battery and EV join mid-run, introducing their end uses after
    // recording has started.
    let battery_capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Assembled Battery",
            &[
                ("capacity_j", json!(battery_capacity_j)),
                ("initial_soc", json!(0.6)),
                ("initial_cell_temp_c", json!(30.0)),
            ],
        ))
        .expect("the battery donor joins mid-run");
    let ev_capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Assembled EV",
            &[
                ("capacity_j", json!(ev_capacity_j)),
                ("charging_level", json!("L1")),
                ("max_charging_power_w", json!(1_800.0)),
                ("charger_capacity_va", json!(1_800.0)),
                ("initial_soc", json!(0.35)),
                ("battery_temp_c", json!(20.0)),
                ("heater_power_w", json!(0.0)),
            ],
        ))
        .expect("the EV donor joins mid-run");
    for _ in 0..2 {
        dwelling.step().expect("the mid-run donors step");
    }

    let water_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
        .expect("the fixture carries a water heater")
        .descriptor()
        .name
        .clone();
    let water_heater_mean = equipment_by_name(&dwelling, &water_heater)
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("the donor water heater reports its mean temperature");
    let battery_energy_before = equipment_by_name(&dwelling, "Assembled Battery")
        .stored_energy_j()
        .expect("the donor battery reports stored energy");
    let ev_soc_before = equipment_by_name(&dwelling, "Assembled EV")
        .telemetry()
        .get(tk::SOC)
        .expect("the donor EV reports SOC");
    let ev_temp_before = equipment_by_name(&dwelling, "Assembled EV")
        .telemetry()
        .get(tk::BATTERY_TEMP_C)
        .expect("the donor EV reports pack temperature");
    let range_state_before = equipment_by_name(&dwelling, range_target)
        .telemetry()
        .get(tk::STATE)
        .expect("the active range reports its state");
    let dryer_phase_before = equipment_by_name(&dwelling, dryer_target)
        .telemetry()
        .get(tk::CYCLE_PHASE)
        .expect("the active dryer reports its cycle phase");
    assert_eq!(range_state_before, 1.0);
    assert!(dryer_phase_before > 0.0);

    let mut water_heater_replacement =
        common::live_matrix_spec("Heat Pump Water Heater", &water_heater);
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        water_heater_replacement
            .typed_overrides
            .insert(key.into(), value);
    }
    dwelling
        .replace_equipment_spec_with_options(
            &water_heater,
            water_heater_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the water-heater Preserve retrofit succeeds");
    for node in 0..2 {
        let temperature = equipment_by_name(&dwelling, &water_heater)
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("the replacement reports its tank nodes");
        assert!(
            (temperature - water_heater_mean).abs() <= 1e-12,
            "water-heater node {node} carries the donor mean: {temperature} vs {water_heater_mean}"
        );
    }

    let expanded_capacity_j = 15.0 * 3.6e6;
    dwelling
        .replace_equipment_spec_with_options(
            "Assembled Battery",
            battery_spec(
                "Assembled Battery",
                &[
                    ("capacity_j", json!(expanded_capacity_j)),
                    ("initial_soc", json!(0.4)),
                    ("initial_cell_temp_c", json!(5.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("the battery Preserve retrofit succeeds");
    let expected_battery_energy =
        battery_energy_before + 0.4 * (expanded_capacity_j - battery_capacity_j);
    let battery_energy_after = equipment_by_name(&dwelling, "Assembled Battery")
        .stored_energy_j()
        .expect("the replacement battery reports stored energy");
    assert!(
        (battery_energy_after - expected_battery_energy).abs() <= 1e-6,
        "the expanded battery conserves stored joules: expected {expected_battery_energy}, got {battery_energy_after}"
    );

    dwelling
        .replace_equipment_spec_with_options(
            "Assembled EV",
            electric_vehicle_spec(
                "Assembled EV",
                &[
                    ("capacity_j", json!(ev_capacity_j)),
                    ("charging_level", json!("L2")),
                    ("max_charging_power_w", json!(7_200.0)),
                    ("charger_capacity_va", json!(7_200.0)),
                    ("initial_soc", json!(0.9)),
                    ("battery_temp_c", json!(5.0)),
                    ("heater_power_w", json!(0.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("the EV Preserve retrofit succeeds");
    let upgraded_ev = equipment_by_name(&dwelling, "Assembled EV");
    assert_eq!(
        upgraded_ev
            .telemetry()
            .get(tk::SOC)
            .expect("upgraded EV reports SOC")
            .to_bits(),
        ev_soc_before.to_bits()
    );
    assert_eq!(
        upgraded_ev
            .telemetry()
            .get(tk::BATTERY_TEMP_C)
            .expect("upgraded EV reports pack temperature")
            .to_bits(),
        ev_temp_before.to_bits()
    );
    assert_eq!(upgraded_ev.inverter_capacity_va(), Some(7_200.0));

    let mut range_replacement = cooking_range_spec(range_target, FuelType::Electric, 1_800.0);
    range_replacement
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec_with_options(
            range_target,
            range_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the appliance Preserve range retrofit succeeds");
    assert_eq!(
        equipment_by_name(&dwelling, range_target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the preserved range stays active immediately after the swap"
    );
    let mut dryer_replacement = clothes_dryer_spec(dryer_target, FuelType::Electric, 1_000.0);
    dryer_replacement
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec_with_options(
            dryer_target,
            dryer_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the appliance Preserve dryer retrofit succeeds");
    assert_eq!(
        equipment_by_name(&dwelling, dryer_target)
            .telemetry()
            .get(tk::CYCLE_PHASE),
        Some(dryer_phase_before),
        "the preserved dryer keeps its cycle phase immediately after the swap"
    );

    // A fresh EV joins after production has started; its automatic driver is
    // seeded from the joining equipment.
    dwelling
        .add_equipment_spec(common::live_matrix_spec("EV", "Joining EV"))
        .expect("the mid-run new EV joins");

    dwelling
        .add_equipment_spec(portable_heater_spec(
            "Assembled Portable",
            1_500.0,
            0.25,
            true,
        ))
        .expect("the portable heater joins mid-run");

    let furnace = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &furnace,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(22.0),
                cooling_setpoint_c: Some(30.0),
                deadband_c: Some(0.5),
            },
            None,
        )
        .expect("the central heating override is valid");

    let mut saw_active_hvac = false;
    for step_index in 0..2 {
        let step = dwelling.step().expect("the concurrent roster steps");
        let portable = equipment_by_name(&dwelling, "Assembled Portable");
        assert_eq!(
            portable.telemetry().get(tk::ELECTRIC_KW),
            Some(1_500.0),
            "step {step_index}: the portable heater draws its rated power beside HVAC"
        );
        assert!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "step {step_index}: the open operable windows stay open beside the portable heater"
        );
        saw_active_hvac |= step.hvac_heating_w > 0.0;
    }
    assert!(
        saw_active_hvac,
        "the central gas furnace runs concurrently with the portable heater and open windows"
    );
    let joining_ev = equipment_by_name(&dwelling, "Joining EV");
    assert_eq!(joining_ev.descriptor().equipment_type.as_ref(), "EV");
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .actor_telemetry
            .keys()
            .any(|name| name.starts_with("EvDriver:Joining EV")),
        "the mid-run new EV seeds its automatic driver actor"
    );

    let result = dwelling.simulate().expect("the assembled run finishes");
    let metrics = result.metrics.as_ref().expect("metrics were requested");
    let per_end_use = &metrics.total_energy_kwh.per_end_use;
    for end_use in ["battery", "ev", "plug_loads", "hvac_heating"] {
        assert!(
            per_end_use.contains_key(end_use),
            "the evolved metrics carry the '{end_use}' end use: {per_end_use:?}"
        );
    }
    let sum: f64 = per_end_use.values().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
        "the evolved end-use accounting closes: sum={sum}, net={net}"
    );
    assert!(
        metrics.efficiency.hvac_cooling_cop.is_none(),
        "the winter run has no cooling call and the portable heater must not invent one"
    );
}

#[test]
fn preserve_renamed_ev_and_battery_replacements_retain_built_in_actor_state() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let ev_spec = |name: &str| {
        let mut spec = common::live_matrix_spec("EV", name);
        spec.typed_overrides
            .insert("capacity_j".into(), json!(60.0 * 3.6e6));
        spec.typed_overrides
            .insert("max_charging_power_w".into(), json!(7200.0));
        spec.typed_overrides
            .insert("initial_soc".into(), json!(0.5));
        spec
    };
    let bms_mode = serde_json::to_string(&json!({
        "SelfConsumption": {
            "min_soc": 0.1,
            "max_soc": 1.0,
            "solar_only_charging": false
        }
    }))
    .expect("SelfConsumption JSON");
    let bms_battery_spec = |name: &str| {
        battery_spec(
            name,
            &[
                ("capacity_j", json!(10.0 * 3.6e6)),
                ("initial_soc", json!(0.6)),
                ("bms_mode", json!(bms_mode)),
                ("min_dwell_steps", json!(4)),
            ],
        )
    };

    dwelling
        .add_equipment_spec(ev_spec("Donor EV"))
        .expect("EV joins");
    dwelling
        .add_equipment_spec(bms_battery_spec("Donor Bat"))
        .expect("Battery joins");
    dwelling.step().expect("donor actors step");

    let snapshot_before = dwelling.telemetry().expect("telemetry before");
    let ev_actor_before = snapshot_before
        .actor_telemetry
        .get("EvDriver:Donor EV")
        .expect("donor EV actor telemetry")
        .clone();
    let bms_actor_before = snapshot_before
        .actor_telemetry
        .get("BatteryManagementActor:Donor Bat")
        .expect("donor BMS actor telemetry")
        .clone();
    assert!(
        bms_actor_before.contains_key("bms_action"),
        "precondition: donor BMS recorded a live action before replacement"
    );

    dwelling
        .replace_equipment_spec_with_options(
            "Donor EV",
            ev_spec("Renamed EV"),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve rename of EV succeeds");
    dwelling
        .replace_equipment_spec_with_options(
            "Donor Bat",
            bms_battery_spec("Renamed Bat"),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve rename of Battery succeeds");

    let snapshot_after = dwelling.telemetry().expect("telemetry after");
    let ev_actor_after = snapshot_after
        .actor_telemetry
        .get("EvDriver:Renamed EV")
        .expect("renamed EV actor telemetry");
    let bms_actor_after = snapshot_after
        .actor_telemetry
        .get("BatteryManagementActor:Renamed Bat")
        .expect("renamed BMS actor telemetry");
    assert_eq!(
        ev_actor_after, &ev_actor_before,
        "a renamed Preserve EV replacement must take over the evicted EvDriver actor's state"
    );
    assert_eq!(
        bms_actor_after, &bms_actor_before,
        "a renamed Preserve Battery replacement must take over the evicted BMS actor's state"
    );
}
