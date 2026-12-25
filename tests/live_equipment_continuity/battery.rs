//! Battery state continuity across equal, expanded, shrunk, and rejected replacements.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::StateTransferPolicy;
use hares_types::{ControlSignal, HaresError, OperatingMode, telemetry_keys as tk};
use serde_json::json;

use crate::helpers::{battery_spec, equipment_by_name};
use crate::live_equipment_fixture::{base_config_with, base_fixture};

#[test]
fn battery_preserve_same_capacity_transfers_checkpoint_state_bit_stably() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Continuity Battery",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.6)),
                ("initial_cell_temp_c", json!(33.5)),
            ],
        ))
        .expect("battery donor joins");
    dwelling
        .apply_control_validated(
            "Continuity Battery",
            ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("battery accepts a charge setpoint");
    dwelling.step().expect("battery donor steps");
    let before = equipment_by_name(&dwelling, "Continuity Battery");
    assert_eq!(
        before.core_output().state.operating_mode,
        Some(OperatingMode::Charging),
        "the bit-stability case covers an actively charging donor"
    );
    let checkpoint_before = before.save_state().expect("donor checkpoint");
    let soc_before = before.telemetry().get(tk::SOC).expect("donor SOC");
    let temp_before = before
        .telemetry()
        .get(tk::CELL_TEMP_C)
        .expect("donor cell temperature");
    let energy_before = before.stored_energy_j().expect("donor stored energy");
    let fade_before = before
        .telemetry()
        .get(tk::CAPACITY_FADE_PCT)
        .expect("donor capacity fade");

    dwelling
        .replace_equipment_spec_with_options(
            "Continuity Battery",
            battery_spec(
                "Continuity Battery",
                &[
                    ("capacity_j", json!(capacity_j)),
                    ("initial_soc", json!(0.2)),
                    ("initial_cell_temp_c", json!(5.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("same-capacity battery preserve succeeds");

    let replaced = equipment_by_name(&dwelling, "Continuity Battery");
    assert_eq!(
        replaced.save_state().expect("replacement checkpoint"),
        checkpoint_before,
        "the active donor's complete checkpoint survives the real replacement entry point"
    );
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("soc").to_bits(),
        soc_before.to_bits(),
        "same-capacity preserve keeps the donor SOC bit-stable"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CELL_TEMP_C)
            .expect("cell temp")
            .to_bits(),
        temp_before.to_bits(),
        "same-capacity preserve keeps the donor cell temperature bit-stable"
    );
    assert_eq!(
        replaced.stored_energy_j().expect("stored energy").to_bits(),
        energy_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CAPACITY_FADE_PCT)
            .expect("capacity fade")
            .to_bits(),
        fade_before.to_bits()
    );
}

#[test]
fn battery_preserve_capacity_expansion_conserves_stored_joules() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j: f64 = 10.0 * 3.6e6;
    let new_capacity_j: f64 = 15.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Expanded Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
                ("initial_cell_temp_c", json!(33.5)),
            ],
        ))
        .expect("battery donor joins");
    let donor_energy_j = equipment_by_name(&dwelling, "Expanded Battery")
        .stored_energy_j()
        .expect("donor stored energy");
    assert_eq!(donor_energy_j.to_bits(), (0.5 * old_capacity_j).to_bits());

    dwelling
        .replace_equipment_spec_with_options(
            "Expanded Battery",
            battery_spec(
                "Expanded Battery",
                &[
                    ("capacity_j", json!(new_capacity_j)),
                    ("initial_soc", json!(0.4)),
                    ("max_charge_w", json!(6000.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("expanded battery preserve succeeds");

    let expected_energy_j = donor_energy_j + 0.4 * (new_capacity_j - old_capacity_j);
    let expected_soc = expected_energy_j / new_capacity_j;
    let replaced = equipment_by_name(&dwelling, "Expanded Battery");
    assert!(
        (replaced
            .stored_energy_j()
            .expect("replacement stored energy")
            - expected_energy_j)
            .abs()
            <= 1e-6,
        "expanded pack must conserve stored joules exactly: expected {expected_energy_j}, got {:?}",
        replaced.stored_energy_j()
    );
    assert!(
        (replaced.telemetry().get(tk::SOC).expect("SOC") - expected_soc).abs() <= 1e-12,
        "expanded pack SOC must be the conserved energy over the fresh nominal capacity"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CELL_TEMP_C)
            .expect("cell temp")
            .to_bits(),
        33.5_f64.to_bits(),
        "unset replacement cell temperature keeps the donor pack temperature"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CAPACITY_FADE_PCT)
            .expect("capacity fade")
            .to_bits(),
        0.0_f64.to_bits(),
        "a capacity change anchors fresh degradation"
    );
}

#[test]
fn battery_preserve_feasible_shrink_conserves_stored_joules() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j = 10.0 * 3.6e6;
    let new_capacity_j = 8.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Feasible Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
            ],
        ))
        .expect("battery donor joins");
    let donor_energy_j = equipment_by_name(&dwelling, "Feasible Shrink Battery")
        .stored_energy_j()
        .expect("donor stored energy");

    dwelling
        .replace_equipment_spec_with_options(
            "Feasible Shrink Battery",
            battery_spec(
                "Feasible Shrink Battery",
                &[
                    ("capacity_j", json!(new_capacity_j)),
                    ("initial_soc", json!(0.4)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("feasible battery shrink preserves the pack");

    let replaced = equipment_by_name(&dwelling, "Feasible Shrink Battery");
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("SOC").to_bits(),
        0.625_f64.to_bits()
    );
    assert_eq!(
        replaced
            .stored_energy_j()
            .expect("replacement stored energy")
            .to_bits(),
        donor_energy_j.to_bits(),
        "a feasible shrink conserves every stored joule"
    );
}

#[test]
fn battery_preserve_infeasible_shrink_and_chemistry_change_fail_closed_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.9)),
            ],
        ))
        .expect("battery donor joins");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();
    let donor_energy = equipment_by_name(&dwelling, "Shrink Battery")
        .stored_energy_j()
        .expect("donor stored energy");

    let err = match dwelling.replace_equipment_spec_with_options(
        "Shrink Battery",
        battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(8.0 * 3.6e6)),
                ("initial_soc", json!(0.5)),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("infeasible capacity shrink must fail closed"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. })
            && text.contains("SOC")
            && text.contains("bounds")
            && text.contains("refusing to clamp"),
        "rejection names the conserved SOC and bounds: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, "Shrink Battery")
            .stored_energy_j()
            .expect("stored energy")
            .to_bits(),
        donor_energy.to_bits()
    );

    let err = match dwelling.replace_equipment_spec_with_options(
        "Shrink Battery",
        battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("lfp")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("battery chemistry change must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("chemistry"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
}
