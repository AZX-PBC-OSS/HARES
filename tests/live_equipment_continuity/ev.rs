//! EV state continuity, charging-strategy handoff, and driver SOC conservation.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::{Equipment, StateTransferPolicy};
use hares_types::telemetry_keys as tk;
use serde_json::json;

use crate::common;
use crate::helpers::{electric_vehicle_spec, equipment_by_name};
use crate::live_equipment_fixture::{base_config_with, base_fixture};

#[test]
fn ev_preserve_l1_to_l2_upgrade_transfers_state_and_adopts_l2_rating() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Continuity EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("charging_level", json!("L1")),
                ("max_charging_power_w", json!(1800.0)),
                ("charger_capacity_va", json!(1800.0)),
                ("initial_soc", json!(0.35)),
                ("battery_temp_c", json!(20.0)),
                ("heater_power_w", json!(0.0)),
            ],
        ))
        .expect("EV donor joins");
    dwelling.step().expect("EV donor steps");
    let before = equipment_by_name(&dwelling, "Continuity EV");
    let soc_before = before.telemetry().get(tk::SOC).expect("EV SOC");
    let temp_before = before
        .telemetry()
        .get(tk::BATTERY_TEMP_C)
        .expect("EV pack temperature");
    let connection_before = before
        .telemetry()
        .get(tk::CONNECTION_STATE)
        .expect("EV connection state");
    let energy_before = before.stored_energy_j().expect("EV stored energy");

    dwelling
        .replace_equipment_spec_with_options(
            "Continuity EV",
            electric_vehicle_spec(
                "Continuity EV",
                &[
                    ("capacity_j", json!(capacity_j)),
                    ("charging_level", json!("L2")),
                    ("max_charging_power_w", json!(7200.0)),
                    ("charger_capacity_va", json!(7200.0)),
                    ("initial_soc", json!(0.9)),
                    ("battery_temp_c", json!(5.0)),
                    ("heater_power_w", json!(0.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("L1 to L2 EV preserve succeeds");

    let replaced = equipment_by_name(&dwelling, "Continuity EV");
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("SOC").to_bits(),
        soc_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::BATTERY_TEMP_C)
            .expect("pack temperature")
            .to_bits(),
        temp_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CONNECTION_STATE)
            .expect("connection state")
            .to_bits(),
        connection_before.to_bits()
    );
    assert_eq!(
        replaced.stored_energy_j().expect("stored energy").to_bits(),
        energy_before.to_bits()
    );
    assert_eq!(
        replaced.inverter_capacity_va(),
        Some(7200.0),
        "the replacement's L2 charger rating comes from its own config"
    );

    dwelling.step().expect("upgraded EV steps");
    let charge_kw = equipment_by_name(&dwelling, "Continuity EV")
        .telemetry()
        .get(tk::ACTIVE_POWER_KW)
        .expect("EV active power telemetry");
    assert!(
        charge_kw > 5.0,
        "the upgraded EVSE charges near the L2 rating immediately, got {charge_kw} kW"
    );
}

#[test]
fn ev_preserve_chemistry_change_and_infeasible_capacity_fail_closed_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.9)),
                ("chemistry", json!("nmc")),
            ],
        ))
        .expect("EV donor joins");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();
    let donor_energy = equipment_by_name(&dwelling, "Bad EV")
        .stored_energy_j()
        .expect("donor stored energy");

    let err = match dwelling.replace_equipment_spec_with_options(
        "Bad EV",
        electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(30.0 * 3.6e6)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("nmc")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("infeasible EV capacity shrink must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("SOC"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, "Bad EV")
            .stored_energy_j()
            .expect("stored energy")
            .to_bits(),
        donor_energy.to_bits()
    );

    let err = match dwelling.replace_equipment_spec_with_options(
        "Bad EV",
        electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("lfp")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("EV chemistry change must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("chemistry"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
}

#[test]
fn ev_preserve_replacement_changing_charging_strategy_succeeds() {
    let low_soc = serde_json::to_string(&json!({
        "LowSoc": { "threshold": 0.6, "target_soc": 0.9 }
    }))
    .expect("LowSoc JSON");
    let immediate = serde_json::to_string(&json!({
        "Immediate": { "target_soc": 0.9 }
    }))
    .expect("Immediate JSON");
    let quick = serde_json::to_string(&json!({
        "QuickThenWait": { "partial_soc": 0.8 }
    }))
    .expect("QuickThenWait JSON");

    let make_ev = |dwelling: &Dwelling, strategy: &str, initial_soc: f64| -> Box<dyn Equipment> {
        let cfg: hares_equipment::ev::EvConfig = serde_json::from_value(json!({
            "capacity_j": 60.0 * 3.6e6,
            "max_charging_power_w": 7200.0,
            "initial_soc": initial_soc,
            "charging_strategy": strategy,
        }))
        .expect("EvConfig from JSON");
        let eq_cfg =
            hares_equipment::EquipmentConfig::from_typed("EV1".to_string(), "EV".to_string(), cfg)
                .expect("typed EV config");
        let mut ev = hares_equipment::ev::Ev::new(eq_cfg.clone());
        ev.init(&eq_cfg, dwelling.latest_env()).expect("EV init");
        Box::new(ev)
    };

    for (donor, replacement, initial_soc, expected_gate) in [
        (&low_soc, &immediate, 0.5, None),
        (&immediate, &low_soc, 0.5, None),
        // Both strategies have one gate, but the donor's closed 0.6 gate
        // must not hold the replacement inside its 0.75..0.8 hysteresis band.
        (&low_soc, &quick, 0.77, Some(1.0)),
    ] {
        let config = base_config_with(&base_fixture(), Duration::hours(2), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        dwelling
            .add_equipment(make_ev(&dwelling, donor, initial_soc))
            .expect("donor EV joins");
        dwelling.step().expect("EV steps");

        let replacement = make_ev(&dwelling, replacement, initial_soc);
        let result = dwelling.replace_equipment_with_options(
            "EV1",
            replacement,
            StateTransferPolicy::Preserve,
        );
        assert!(
            result.is_ok(),
            "Preserve EV replacement changing strategy must succeed in both gate-count \
             directions, got: {:?}",
            result.err().map(|e| e.to_string())
        );
        if let Some(expected) = expected_gate {
            let snapshot = dwelling.telemetry().expect("telemetry after replacement");
            assert_eq!(
                snapshot
                    .actor_telemetry
                    .get("EvDriver:EV1")
                    .and_then(|telemetry| telemetry.get("soc_gate_charging_allowed")),
                Some(&expected),
                "a same-gate-count strategy change must initialize the replacement's gate"
            );
        }
    }
}

#[test]
fn ev_driver_preserve_capacity_change_uses_conserved_soc() {
    let ev_spec = |name: &str, capacity_j: f64, initial_soc: f64| {
        let mut spec = common::live_matrix_spec("EV", name);
        for (key, value) in [
            ("capacity_j", json!(capacity_j)),
            ("initial_soc", json!(initial_soc)),
            ("battery_temp_c", json!(20.0)),
            ("heater_power_w", json!(0.0)),
            (
                "charging_strategy",
                json!(r#"{"LowSoc":{"threshold":0.5,"target_soc":0.9}}"#),
            ),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_capacity = 30.0 * 3.6e6;
    dwelling
        .add_equipment_spec(ev_spec("EV1", donor_capacity, 0.7))
        .expect("donor EV joins");
    dwelling.step().expect("donor EV steps");

    dwelling
        .replace_equipment_spec_with_options(
            "EV1",
            ev_spec("EV1", 2.0 * donor_capacity, 0.9),
            StateTransferPolicy::Preserve,
        )
        .expect("preserve capacity-changing replacement");

    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV1")
        .expect("replacement EV present")
        .telemetry()
        .get(tk::SOC)
        .expect("replacement SOC");
    assert!(
        (soc_after - 0.35).abs() < 1e-6,
        "precondition: stored energy conserved to ~0.35, got {soc_after}"
    );

    dwelling.step().expect("post-replacement step");
    let power_kw = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV1")
        .expect("replacement EV present")
        .telemetry()
        .get(tk::ACTIVE_POWER_KW);
    let snap = dwelling.telemetry().expect("telemetry");
    let actor = snap
        .actor_telemetry
        .get("EvDriver:EV1")
        .expect("EV driver telemetry");
    assert_eq!(
        actor.get("soc_gate_charging_allowed"),
        Some(&1.0),
        "conserved SOC 0.35 is below the 0.5 LowSoc gate and must allow charging"
    );
    assert!(
        power_kw.unwrap_or(0.0) > 0.0,
        "the replacement EV at conserved SOC 0.35 must charge; got {power_kw:?} kW"
    );
}

#[test]
fn ev_driver_renamed_preserve_capacity_change_uses_conserved_soc() {
    let ev_spec = |name: &str, capacity_j: f64, initial_soc: f64| {
        let mut spec = common::live_matrix_spec("EV", name);
        for (key, value) in [
            ("capacity_j", json!(capacity_j)),
            ("initial_soc", json!(initial_soc)),
            ("battery_temp_c", json!(20.0)),
            ("heater_power_w", json!(0.0)),
            (
                "charging_strategy",
                json!(r#"{"LowSoc":{"threshold":0.5,"target_soc":0.9}}"#),
            ),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_capacity = 30.0 * 3.6e6;
    dwelling
        .add_equipment_spec(ev_spec("EV1", donor_capacity, 0.7))
        .expect("donor EV joins");
    dwelling.step().expect("donor EV steps");

    dwelling
        .replace_equipment_spec_with_options(
            "EV1",
            ev_spec("EV2", 2.0 * donor_capacity, 0.9),
            StateTransferPolicy::Preserve,
        )
        .expect("renamed preserve capacity-changing replacement");

    dwelling.step().expect("post-replacement step");
    let snap = dwelling.telemetry().expect("telemetry");
    let actor = snap
        .actor_telemetry
        .get("EvDriver:EV2")
        .expect("renamed EV driver telemetry");
    assert_eq!(
        actor.get("soc_gate_charging_allowed"),
        Some(&1.0),
        "a renamed capacity-changing Preserve swap must re-seed the driver from conserved SOC"
    );
}
