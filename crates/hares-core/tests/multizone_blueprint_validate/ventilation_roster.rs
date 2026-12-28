//! Multi-zone blueprint behavior: ventilation roster.

use super::*;
use crate::multizone_fixture::*;

#[test]
fn attached_non_primary_ventilation_fan_routes_to_declared_zone_and_unbound_fails_closed() {
    use hares_core::Dwelling;
    let run = |target: &str| {
        let mut config = multi_zone_manifest_config();
        let InputSource::Text(text) = &config.hpxml else {
            panic!("helper carries a text HPXML");
        };
        let xml = text.replace(
            "<AttachedToZone idref=\"living\"/>",
            &format!("<AttachedToZone idref=\"{target}\"/>"),
        );
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
        config
    };

    let config = run("sunroom");
    let mut dwelling = Dwelling::from_config(config).expect("attached sunroom fan builds");
    let rated_flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the attached fan registers its flow on the sunroom zone");
    assert!(
        rated_flow > 0.0,
        "the sunroom's registered ventilation flow is positive: {rated_flow}"
    );
    assert!(
        !dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .contains_key(&hares_types::ZoneId(1)),
        "the non-primary fan must not register flow on the primary zone"
    );
    for _ in 0..4 {
        dwelling.step().expect("the attached fan step runs");
    }
    let sunroom_with_fan = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&hares_types::ZoneId(2))
            .copied(),
        Some(rated_flow),
        "the per-step flow propagation keeps targeting the declared zone"
    );

    let config = run("living");
    let mut living_fan = Dwelling::from_config(config).expect("attached living fan builds");
    for _ in 0..4 {
        living_fan.step().expect("the primary fan step runs");
    }
    let sunroom_without_fan = living_fan
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert!(
        (sunroom_with_fan - sunroom_without_fan).abs() > 1e-6,
        "routing the fan to the sunroom changes the sunroom temperature: {sunroom_with_fan} vs {sunroom_without_fan}"
    );

    // An unbound fan in a multi-zone building fails closed.
    let mut unbound = multi_zone_manifest_config();
    unbound.hpxml = InputSource::Path(
        project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    );
    let err = Dwelling::from_config(unbound)
        .err()
        .expect("an unbound multi-zone fan must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Ventilation Fan") && message.contains("explicit zone binding"),
        "the error names the unbound fan: {message}"
    );
}

#[test]
fn primary_zone_and_one_zone_scheduled_ventilation_keep_the_global_column_path() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let with_primary = TWO_ZONE_MANIFEST_ZONES.replace(
        "volume_m3 = 97.2",
        "volume_m3 = 97.2\nventilation_schedule_column = \"ventilation_flow_m3_s\"",
    );
    let without_path = dir.path().join("without-primary.toml");
    let with_path = dir.path().join("with-primary.toml");
    std::fs::write(
        &without_path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write control toml");
    std::fs::write(
        &with_path,
        synthetic_two_zone_toml(&with_primary, &ventilation, ""),
    )
    .expect("write primary-ventilated toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("primary scheduled vent builds");
        for _ in 0..2 {
            dwelling.step().expect("primary scheduled vent steps");
        }
        let temps: Vec<f64> = dwelling
            .latest_env()
            .zones
            .iter()
            .map(|zone| zone.temperature_c)
            .collect();
        let cols = dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_schedule_cols
            .clone();
        (temps, cols)
    };
    let (without_temps, without_cols) = run(&without_path);
    let (with_temps, with_cols) = run(&with_path);
    assert_eq!(
        with_temps, without_temps,
        "the primary zone's global-column declaration must deduplicate to the untouched legacy path"
    );
    assert!(
        with_cols.is_empty(),
        "the primary declaration does not add a duplicate per-zone schedule entry: {with_cols:?}"
    );
    assert!(without_cols.is_empty());

    let manifest = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 48.0
volume_m3 = 129.6
ventilation_schedule_column = "ventilation_flow_m3_s"
"#;
    let legacy_path = dir.path().join("legacy-vent.toml");
    let manifest_path = dir.path().join("normalized-vent.toml");
    std::fs::write(
        &legacy_path,
        format!("{}{}", synthetic_toml(""), ventilation),
    )
    .expect("write legacy scheduled-vent toml");
    std::fs::write(
        &manifest_path,
        format!("{}{}", synthetic_toml(manifest), ventilation),
    )
    .expect("write manifest scheduled-vent toml");
    let run_one = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("synthetic dwelling builds");
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(dwelling.step().expect("synthetic step runs"));
        }
        let resolved = dwelling.resolved_model().clone();
        let run = dwelling.finish().expect("synthetic run finishes");
        (
            steps,
            run.metrics.clone(),
            resolved,
            run.reports
                .iter()
                .flat_map(|report| report.batches().iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let legacy = run_one(&legacy_path);
    let candidate = run_one(&manifest_path);
    assert_same_observables(
        "one-zone SyntheticTomlConfig scheduled ventilation",
        &legacy,
        &candidate,
    );
}

#[test]
fn manifest_binds_a_ventilation_fan_to_a_floating_zone() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
        "<SystemIdentifier id='WholeVentilationFan'/>",
    )));
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        "{manifest}\n[[hvac_bindings]]\nequipment = \"WholeVentilationFan\"\nzone_key = \"sunroom\"\n"
    ))));
    let dwelling = Dwelling::from_config(config).expect("a fan may serve a floating indoor zone");
    let flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the sidecar routes the fan to the sunroom");
    assert!(flow > 0.0);

    let mut invalid = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &invalid.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    invalid.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest.replace(
        "equipment = \"HeatingSystem1\"\nzone_key = \"living\"",
        "equipment = \"HeatingSystem1\"\nzone_key = \"sunroom\"",
    ))));
    let err = Dwelling::from_config(invalid)
        .err()
        .expect("space-conditioning equipment still requires a conditioned zone");
    assert!(
        err.to_string().contains("conditioned zone"),
        "the error names the conditioned-zone rule: {err}"
    );
}

/// A secondary-zone ventilation fan's effective (schedule-scaled) flow is
/// runtime solver state; checkpoint restore must resume it instead of the
/// construction-time rated flow.
#[test]
fn secondary_zone_effective_ventilation_flow_survives_checkpoint_restore() {
    use hares_core::Dwelling;

    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    let xml = xml
        .replace(
            "<AttachedToZone idref=\"living\"/>",
            "<AttachedToZone idref=\"sunroom\"/>",
        )
        .replace(
            "<HoursInOperation>24.0</HoursInOperation>",
            "<HoursInOperation>8.0</HoursInOperation>",
        );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));

    let mut continuous = Dwelling::from_config(config.clone()).expect("continuous dwelling builds");
    continuous.step().expect("continuous step runs");
    let saved_flow = continuous
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the sunroom fan sets a secondary-zone effective flow");
    assert!(saved_flow > 0.0);

    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    let mut restored = Dwelling::from_config(config).expect("restore target builds");
    let rated_flow = restored
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the restore target carries the rated flow before load");
    assert_ne!(
        rated_flow.to_bits(),
        saved_flow.to_bits(),
        "the test is non-vacuous only when the effective flow differs from the rated flow"
    );
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores");

    let restored_flow = restored
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the restored solver retains the secondary-zone entry");
    assert_eq!(
        restored_flow.to_bits(),
        saved_flow.to_bits(),
        "the scheduled effective flow must survive checkpoint restore bitwise"
    );

    let mut expected_steps = Vec::new();
    for _ in 0..3 {
        expected_steps.push(
            continuous
                .step()
                .expect("continuous post-restore step runs"),
        );
    }
    let mut actual_steps = Vec::new();
    for _ in 0..3 {
        actual_steps.push(restored.step().expect("restored post-restore step runs"));
    }
    assert_eq!(
        actual_steps, expected_steps,
        "subsequent step results must match the uninterrupted run"
    );
    let continuous_result = continuous.finish().expect("continuous run finishes");
    let restored_result = restored.finish().expect("restored run finishes");
    assert_eq!(
        restored_result.reports[0].batches(),
        continuous_result.reports[0].batches(),
        "subsequent frames must match the uninterrupted run"
    );
}

#[test]
fn restore_building_state_does_not_carry_prior_live_roster_physics() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let fresh_config = |hours_in_operation: Option<f64>| {
        let mut config = multi_zone_manifest_config();
        if let Some(hours) = hours_in_operation {
            let InputSource::Text(xml) = &config.hpxml else {
                panic!("helper carries text HPXML");
            };
            let updated = xml.replace(
                "<HoursInOperation>24.0</HoursInOperation>",
                &format!("<HoursInOperation>{hours}</HoursInOperation>"),
            );
            assert_ne!(
                updated,
                xml.as_ref(),
                "the fresh segment's fan carries HoursInOperation"
            );
            config.hpxml = InputSource::Text(std::sync::Arc::from(updated));
        }
        config
    };

    for hours_in_operation in [None, Some(8.0)] {
        // The reference checkpoint carries the same initial building state but
        // the fresh segment's own roster, so the only difference between the
        // two restores is the prior segment's live HRV physics in the snapshot.
        let baseline =
            Dwelling::from_config(fresh_config(hours_in_operation)).expect("baseline builds");
        let baseline_checkpoint = baseline
            .save_checkpoint()
            .expect("baseline checkpoint saves");
        assert!(!baseline.thermal_solver().config().ventilation.balanced);

        let mut donor = Dwelling::from_config(multi_zone_manifest_config()).expect("donor builds");
        let name = donor
            .equipment()
            .iter()
            .find(|e| e.ventilation_roster_physics().is_some())
            .map(|e| e.descriptor().name.clone())
            .expect("fan present");
        let replacement = live_ventilation_fan_with_hours(
            &donor,
            &name,
            ZoneId(1),
            "hrv",
            Some(0.75),
            hours_in_operation,
        );
        donor
            .replace_equipment(&name, replacement)
            .expect("fan replaced with HRV");
        let checkpoint = donor.save_checkpoint().expect("checkpoint saves");

        let mut restored =
            Dwelling::from_config(fresh_config(hours_in_operation)).expect("segment builds");
        let fresh_rated_flow = restored.thermal_solver().config().ventilation_flow_m3_s;
        let fresh_effective_flow = restored
            .equipment()
            .iter()
            .find_map(|equipment| equipment.effective_ventilation_flow_m3_s())
            .expect("fresh segment carries a ventilation fan");
        if let Some(hours) = hours_in_operation {
            assert!(
                fresh_rated_flow > 0.0 && (fresh_rated_flow - fresh_effective_flow).abs() > 1e-9,
                "hours_in_operation={hours} must make the fresh segment's rated flow                  ({fresh_rated_flow}) differ from its equipment effective flow                  ({fresh_effective_flow}) so the restore's fresh-roster source is non-vacuous"
            );
        }
        let mut reference =
            Dwelling::from_config(fresh_config(hours_in_operation)).expect("ref builds");
        restored
            .restore_building_state(&checkpoint)
            .expect("building state restores");
        reference
            .restore_building_state(&baseline_checkpoint)
            .expect("reference building state restores");
        assert!(!restored.thermal_solver().config().ventilation.balanced);
        assert_eq!(
            restored.thermal_solver().config().ventilation_flow_m3_s,
            fresh_rated_flow,
            "restore must preserve the fresh solver's rated construction flow rather than              substituting the equipment's hour-scaled effective flow"
        );
        let restored_step = restored.step().expect("restored step");
        let reference_step = reference.step().expect("reference step");
        assert_eq!(
            restored_step,
            reference_step,
            "fresh segment first step after restore_building_state must match a restore with the \
             fresh segment's roster (hours_in_operation={hours_in_operation:?}); restored \
             balanced={} direction={:?} recovery={}",
            restored.thermal_solver().config().ventilation.balanced,
            restored
                .thermal_solver()
                .config()
                .ventilation
                .mechanical_direction,
            restored
                .thermal_solver()
                .config()
                .ventilation
                .sensible_recovery_efficiency,
        );
    }
}

#[test]
fn restore_building_state_on_a_started_target_installs_declared_roster_not_last_step_flow() {
    use hares_core::Dwelling;
    use std::sync::Arc;

    let fresh_config = || {
        let mut config = multizone_config(32, false, Vec::new());
        let InputSource::Text(xml) = &config.hpxml else {
            panic!("fixture carries text HPXML");
        };
        let updated = xml.replace(
            "<HoursInOperation>24.0</HoursInOperation>",
            "<HoursInOperation>8.0</HoursInOperation>",
        );
        assert_ne!(updated, xml.as_ref(), "the fan carries HoursInOperation");
        config.hpxml = InputSource::Text(Arc::from(updated));
        config
    };

    let mut source = Dwelling::from_config(fresh_config()).expect("source builds");
    for _ in 0..3 {
        source.step().expect("source step");
    }
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");

    let mut reference = Dwelling::from_config(fresh_config()).expect("reference builds");
    let mut started = Dwelling::from_config(fresh_config()).expect("started builds");
    for _ in 0..3 {
        started.step().expect("started step");
    }
    let construction_flows = reference
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .clone();
    let dynamic_flows = started
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .clone();
    assert_ne!(
        construction_flows, dynamic_flows,
        "a stepped target's solver zone flows must differ from its declared construction roster"
    );

    // A donor stepped identically then given a live HRV replacement carries
    // the same building shell state as `checkpoint` but a distinct live
    // ventilation snapshot, so a restore that erroneously carried the
    // checkpoint's dynamic roster would diverge from one that installs the
    // target's declared roster.
    let mut donor = Dwelling::from_config(fresh_config()).expect("donor builds");
    for _ in 0..3 {
        donor.step().expect("donor step");
    }
    let fan_name = donor
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the fixture carries a ventilation fan");
    let replacement = live_ventilation_fan_with_hours(
        &donor,
        &fan_name,
        hares_types::ZoneId(1),
        "hrv",
        Some(0.75),
        None,
    );
    donor
        .replace_equipment(&fan_name, replacement)
        .expect("the donor fan is replaced with an HRV");
    let donor_checkpoint = donor.save_checkpoint().expect("donor checkpoint saves");

    reference
        .restore_building_state(&checkpoint)
        .expect("reference restores");
    started
        .restore_building_state(&checkpoint)
        .expect("started restores");
    let restored_started_flows = started
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .clone();
    assert_eq!(
        restored_started_flows,
        construction_flows,
        "restore_building_state on a started target must install the target's declared \
         construction roster flows ({construction_flows:?}), not its last-step dynamic flows \
         ({dynamic_flows:?}); reference restored {:?}",
        reference
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
    );
    let restored_started = started.thermal_solver().config();
    let restored_reference = reference.thermal_solver().config();
    assert_eq!(
        restored_started.ventilation.balanced,
        restored_reference.ventilation.balanced
    );
    assert_eq!(
        restored_started.ventilation.mechanical_direction,
        restored_reference.ventilation.mechanical_direction
    );
    assert_eq!(
        restored_started.ventilation.sensible_recovery_efficiency,
        restored_reference.ventilation.sensible_recovery_efficiency
    );
    assert_eq!(
        restored_started.ventilation.latent_recovery_efficiency,
        restored_reference.ventilation.latent_recovery_efficiency
    );
    assert_eq!(
        restored_started.ventilation_flow_m3_s,
        restored_reference.ventilation_flow_m3_s
    );
    assert_eq!(
        restored_started.ventilation.zone_flow_m3_s,
        restored_reference.ventilation.zone_flow_m3_s
    );

    let mut control = Dwelling::from_config(fresh_config()).expect("control builds");
    for _ in 0..3 {
        control.step().expect("control step");
    }
    control
        .restore_building_state(&donor_checkpoint)
        .expect("control restores");
    let started_step = started.step().expect("started step");
    let control_step = control.step().expect("control step after restore");
    assert_eq!(
        started_step, control_step,
        "the first re-run step after restore_building_state must match an identically \
         stepped control target restoring an equal-shell-state checkpoint whose live \
         ventilation snapshot differs"
    );
}

#[test]
fn restore_building_state_installs_a_live_mutated_targets_declared_roster() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;
    use std::sync::Arc;

    let fresh_config = || {
        let mut config = multizone_config(32, false, Vec::new());
        let InputSource::Text(xml) = &config.hpxml else {
            panic!("fixture carries text HPXML");
        };
        let updated = xml.replace(
            "<HoursInOperation>24.0</HoursInOperation>",
            "<HoursInOperation>8.0</HoursInOperation>",
        );
        assert_ne!(updated, xml.as_ref(), "the fan carries HoursInOperation");
        config.hpxml = InputSource::Text(Arc::from(updated));
        config
    };
    let replace_fan_with_hrv = |dwelling: &mut Dwelling| {
        let name = dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.ventilation_roster_physics().is_some())
            .map(|equipment| equipment.descriptor().name.clone())
            .expect("the fixture carries a ventilation fan");
        let replacement = live_ventilation_fan_with_hours(
            dwelling,
            &name,
            ZoneId(1),
            "hrv",
            Some(0.75),
            Some(8.0),
        );
        dwelling
            .replace_equipment(&name, replacement)
            .expect("the fan is replaced with a live HRV");
    };
    let assert_restored_hrv_declaration = |dwelling: &Dwelling| {
        let config = dwelling.thermal_solver().config();
        assert!(
            (config.ventilation_flow_m3_s - 0.03).abs() < 1e-12,
            "restore installs the live HRV-rated flow 0.03, not last-step dynamic flow: {}",
            config.ventilation_flow_m3_s
        );
        assert!(
            config.ventilation.zone_flow_m3_s.is_empty(),
            "the primary-zone HRV flow lands on the primary flow, not a secondary-zone map"
        );
        assert!(
            config.ventilation.balanced,
            "the live HRV's balanced declaration survives restore"
        );
        assert!(
            (config.ventilation.sensible_recovery_efficiency - 0.75).abs() < 1e-12,
            "the live HRV's 0.75 recovery declaration survives restore: {}",
            config.ventilation.sensible_recovery_efficiency
        );
    };

    // An unstepped target with a live HRV replacement restores its current
    // live declaration against a checkpoint whose own roster is the
    // build-time exhaust fan.
    let baseline = Dwelling::from_config(fresh_config()).expect("baseline builds");
    let baseline_checkpoint = baseline.save_checkpoint().expect("baseline saves");
    let mut unstepped_target = Dwelling::from_config(fresh_config()).expect("target builds");
    replace_fan_with_hrv(&mut unstepped_target);
    let mut unstepped_reference = Dwelling::from_config(fresh_config()).expect("reference builds");
    replace_fan_with_hrv(&mut unstepped_reference);
    let reference_checkpoint = unstepped_reference
        .save_checkpoint()
        .expect("reference checkpoint saves");
    unstepped_target
        .restore_building_state(&baseline_checkpoint)
        .expect("the unstepped target restores");
    unstepped_reference
        .restore_building_state(&reference_checkpoint)
        .expect("the reference restores its equal-shell-state checkpoint");
    assert_restored_hrv_declaration(&unstepped_target);
    assert_restored_hrv_declaration(&unstepped_reference);
    assert_eq!(
        unstepped_target.step().expect("target step"),
        unstepped_reference.step().expect("reference step"),
        "an unstepped live-mutated target's first re-run step matches a fresh reference \
         with the same mutation history"
    );

    // A started target with the same live replacement restores its current
    // HRV declaration, never the build-time exhaust roster or last-step
    // hours-scaled effective flow.
    let mut started_target = Dwelling::from_config(fresh_config()).expect("started builds");
    for _ in 0..3 {
        started_target.step().expect("started step");
    }
    replace_fan_with_hrv(&mut started_target);
    started_target
        .step()
        .expect("started target post-mutation step");
    let mut started_control = Dwelling::from_config(fresh_config()).expect("control builds");
    for _ in 0..3 {
        started_control.step().expect("control step");
    }
    replace_fan_with_hrv(&mut started_control);
    started_control.step().expect("control post-mutation step");
    let target_baseline = Dwelling::from_config(fresh_config()).expect("target baseline builds");
    let target_baseline_checkpoint = target_baseline
        .save_checkpoint()
        .expect("target baseline saves");
    let control_baseline = Dwelling::from_config(fresh_config()).expect("control baseline builds");
    let control_baseline_checkpoint = control_baseline
        .save_checkpoint()
        .expect("control baseline saves");
    started_target
        .restore_building_state(&target_baseline_checkpoint)
        .expect("the started target restores");
    started_control
        .restore_building_state(&control_baseline_checkpoint)
        .expect("the started control restores");
    assert_restored_hrv_declaration(&started_target);
    assert_eq!(
        started_target.step().expect("started target step"),
        started_control.step().expect("control step after restore"),
        "a started live-mutated target's first re-run step matches an identically stepped \
         and mutated control restoring an equal-building-state baseline checkpoint"
    );
}

#[test]
fn restore_building_state_preserves_fresh_secondary_zone_roster_flow() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let fresh_config = || {
        multi_zone_config_with_second_fan(
            r#"<VentilationFan>
                  <SystemIdentifier id='SecondVentilationFan'/>
                  <FanType>exhaust only</FanType>
                  <RatedFlowRate>30.0</RatedFlowRate>
                  <HoursInOperation>24.0</HoursInOperation>
                  <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                  <AttachedToZone idref="sunroom"/>
                  <FanPower>10.0</FanPower>
                </VentilationFan>"#,
        )
    };
    let baseline = Dwelling::from_config(fresh_config()).expect("baseline builds");
    let baseline_checkpoint = baseline
        .save_checkpoint()
        .expect("baseline checkpoint saves");
    let donor = Dwelling::from_config(multi_zone_manifest_config()).expect("donor builds");
    assert!(
        donor
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .is_empty(),
        "the donor lacks the fresh segment's secondary-zone fan"
    );
    let donor_checkpoint = donor.save_checkpoint().expect("donor checkpoint saves");

    let mut restored = Dwelling::from_config(fresh_config()).expect("restore target builds");
    let mut reference = Dwelling::from_config(fresh_config()).expect("reference builds");
    restored
        .restore_building_state(&donor_checkpoint)
        .expect("building state restores without the donor's secondary fan");
    reference
        .restore_building_state(&baseline_checkpoint)
        .expect("reference building state restores");
    assert!(
        restored
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&ZoneId(2))
            .is_some_and(|flow| *flow > 0.0),
        "the fresh segment's secondary-zone flow must survive the donor restore"
    );
    assert_eq!(
        restored.step().expect("restored step"),
        reference.step().expect("reference step"),
        "the prior segment's missing secondary fan must not remove the fresh segment's airflow"
    );
}

#[test]
fn load_checkpoint_restores_prior_live_roster_physics() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut donor = Dwelling::from_config(multi_zone_manifest_config()).expect("donor builds");
    let name = donor
        .equipment()
        .iter()
        .find(|e| e.ventilation_roster_physics().is_some())
        .map(|e| e.descriptor().name.clone())
        .expect("fan present");
    let replacement = live_ventilation_fan(&donor, &name, ZoneId(1), "hrv", Some(0.75));
    donor
        .replace_equipment(&name, replacement)
        .expect("fan replaced with HRV");
    donor.step().expect("donor step");
    let checkpoint = donor.save_checkpoint().expect("checkpoint saves");

    let mut restored = Dwelling::from_config(multi_zone_manifest_config()).expect("target builds");
    let target_name = restored
        .equipment()
        .iter()
        .find(|e| e.ventilation_roster_physics().is_some())
        .map(|e| e.descriptor().name.clone())
        .expect("target fan present");
    let target_replacement =
        live_ventilation_fan(&restored, &target_name, ZoneId(1), "hrv", Some(0.75));
    restored
        .replace_equipment(&target_name, target_replacement)
        .expect("target fan replaced with the same live HRV config");
    assert_ne!(
        restored
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency
            .to_bits(),
        donor
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency
            .to_bits(),
        "the test is non-vacuous only when the target's rated recovery differs from the \
         donor's stepped effective recovery"
    );
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores");
    assert!(restored.thermal_solver().config().ventilation.balanced);
    assert_eq!(
        restored
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        donor
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction
    );
    assert_eq!(
        restored
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency
            .to_bits(),
        donor
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency
            .to_bits()
    );
    let expected = donor.step().expect("donor next step");
    let actual = restored.step().expect("restored next step");
    assert_eq!(
        actual, expected,
        "full checkpoint resume must keep the prior segment's live HRV roster physics"
    );
}

/// Every explicitly bound ventilation fan reaches its declared zone, not
/// just the first resolved fan in the roster.
#[test]
fn each_bound_ventilation_fan_reaches_its_declared_zone() {
    use hares_core::Dwelling;

    let first = hares_types::ZoneId(1);
    let second = hares_types::ZoneId(2);
    let one_fan = multi_zone_manifest_config();
    let two_fan = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SecondVentilationFan'/>
              <FanType>exhaust only</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let mut single = Dwelling::from_config(one_fan).expect("one-fan dwelling builds");
    let mut both = Dwelling::from_config(two_fan).expect("two-fan dwelling builds");
    let sunroom_flow = both
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&second)
        .copied()
        .expect("the second fan's sunroom flow reaches the solver");
    assert!(sunroom_flow > 0.0);
    assert_eq!(
        both.thermal_solver().config().ventilation_flow_m3_s,
        single.thermal_solver().config().ventilation_flow_m3_s,
        "the non-primary fan must not clobber the primary fan's scalar flow"
    );
    assert!(
        !single
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .contains_key(&second),
        "the one-fan control has no sunroom ventilation entry"
    );
    assert_eq!(
        both.thermal_solver().config().indoor_zone_id,
        first,
        "the primary zone fixture stays zone 1"
    );

    single.step().expect("one-fan step runs");
    both.step().expect("two-fan step runs");
    let single_sunroom = single
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == second)
        .expect("sunroom zone")
        .temperature_c;
    let both_sunroom = both
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == second)
        .expect("sunroom zone")
        .temperature_c;
    assert!(
        (both_sunroom - single_sunroom).abs() > 1e-6,
        "the second fan must couple live to its sunroom zone: {both_sunroom} vs {single_sunroom}"
    );
    assert!(
        both.thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&second)
            .is_some_and(|flow| *flow > 0.0),
        "the per-step propagation keeps the second fan's zone flow"
    );
}

#[test]
fn multi_zone_ventilation_rejects_mixed_fan_recovery_models() {
    let config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SunroomHrv'/>
              <FanType>heat recovery ventilator</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let err = hares_core::Dwelling::from_config(config)
        .err()
        .expect("mixed exhaust and HRV physics must not silently share one global recovery model");
    assert!(
        err.to_string().contains("ventilation fans") && err.to_string().contains("recovery"),
        "the rejection names the unsupported mixed recovery settings: {err}"
    );
}

#[test]
fn multi_zone_ventilation_rejects_multiple_heat_recovery_fans() {
    let mut config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SunroomHrv'/>
              <FanType>heat recovery ventilator</FanType>
              <RatedFlowRate>56.99</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>
              <FanPower>19.95</FanPower>
            </VentilationFan>"#,
    );
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replacen(
        "<FanType>exhaust only</FanType>",
        "<FanType>heat recovery ventilator</FanType><SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>",
        1,
    )));

    let err = hares_core::Dwelling::from_config(config).err().expect(
        "two HRVs can diverge under bypass or defrost and cannot share global effectiveness",
    );
    assert!(
        err.to_string().contains("at most one heat-recovery fan"),
        "the rejection names the multi-zone heat-recovery limit: {err}"
    );
}

#[test]
fn multi_zone_ventilation_rejects_duplicate_zone_fans() {
    let config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SecondLivingFan'/>
              <FanType>exhaust only</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="living"/>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let err = hares_core::Dwelling::from_config(config)
        .err()
        .expect("two fans in one zone must not silently overwrite each other's flow");
    assert!(
        err.to_string().contains("both target zone 1"),
        "the rejection names the duplicated zone binding: {err}"
    );
}

#[test]
fn live_ventilation_fan_addition_rejects_duplicate_zone() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let before = dwelling.equipment().len();
    let fan = live_ventilation_fan(
        &dwelling,
        "SecondLivingFan",
        ZoneId(1),
        "exhaust only",
        None,
    );
    let err = dwelling
        .add_equipment(fan)
        .expect_err("a live second fan in one zone must be rejected like construction");
    assert!(
        err.to_string().contains("both target zone 1"),
        "the rejection names the duplicated zone binding: {err}"
    );
    assert_eq!(
        dwelling.equipment().len(),
        before,
        "a rejected fan addition leaves the roster unchanged"
    );
}

#[test]
fn live_ventilation_fan_replacement_excludes_evicted_and_checks_survivors() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let sunroom_fan =
        live_ventilation_fan(&dwelling, "SunroomFan", ZoneId(2), "exhaust only", None);
    dwelling
        .add_equipment(sunroom_fan)
        .expect("a compatible fan in another zone joins the live roster");

    let duplicate =
        live_ventilation_fan(&dwelling, &existing_name, ZoneId(2), "exhaust only", None);
    let err = match dwelling.replace_equipment(&existing_name, duplicate) {
        Ok(_) => panic!("a replacement targeting a surviving fan's zone must be rejected"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("both target zone 2"),
        "the rejection names the surviving duplicate zone: {err}"
    );

    let replacement =
        live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "exhaust only", None);
    let evicted = dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("replacing a fan in its own zone must not collide with the evicted fan");
    assert_eq!(evicted.descriptor().name, existing_name);
    let zones: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().zone)
        .collect();
    assert_eq!(zones, vec![Some(ZoneId(1)), Some(ZoneId(2))]);
}

#[test]
fn live_ventilation_fan_removal_clears_zone_flow() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let sunroom = ZoneId(2);
    let fan = live_ventilation_fan(&dwelling, "SunroomFan", sunroom, "exhaust only", None);
    dwelling
        .add_equipment(fan)
        .expect("a compatible secondary-zone fan joins");
    dwelling
        .step()
        .expect("the fan propagates its effective flow");
    assert!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&sunroom)
            .is_some_and(|flow| *flow > 0.0),
        "the live fan reaches the secondary zone before removal"
    );

    dwelling
        .remove_equipment("SunroomFan")
        .expect("the live fan leaves the roster");
    for step in 0..2 {
        assert!(
            !dwelling
                .thermal_solver()
                .config()
                .ventilation
                .zone_flow_m3_s
                .contains_key(&sunroom),
            "the removed fan leaves no active zone flow at boundary {step}"
        );
        if step == 0 {
            dwelling.step().expect("the dwelling steps without the fan");
        }
    }
}

#[test]
fn live_fan_removal_restores_the_balanced_no_fan_baseline() {
    use hares_core::Dwelling;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let fan_names: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .collect();
    assert!(
        !fan_names.is_empty(),
        "the fixture starts with a bound ventilation fan"
    );
    for name in fan_names {
        dwelling
            .remove_equipment(&name)
            .expect("the live fan leaves the roster");
    }

    let config = dwelling.thermal_solver().config();
    assert!(!config.ventilation.balanced);
    assert_eq!(
        config.ventilation.mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        "removing the last fan restores the construction balanced baseline"
    );
    assert_eq!(config.ventilation.sensible_recovery_efficiency, 0.0);
    assert_eq!(config.ventilation.latent_recovery_efficiency, 0.0);
    assert_eq!(config.ventilation_flow_m3_s, 0.0);
    assert!(config.ventilation.zone_flow_m3_s.is_empty());
}

#[test]
fn live_fan_changes_reconcile_scheduled_flow_and_direction() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let path = dir.path().join("scheduled-ventilation.toml");
    std::fs::write(
        &path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write scheduled ventilation toml");
    let ventilation_conductance = |dwelling: &mut Dwelling| -> f64 {
        dwelling.step().expect("the scheduled step runs");
        let gains = dwelling.thermal_solver().component_gains();
        let zone_temp = dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id == ZoneId(1))
            .expect("the living zone is present")
            .temperature_c;
        let delta_t = dwelling.latest_env().weather.outdoor_temp_c - zone_temp;
        gains.ventilation_w / delta_t
    };

    let mut fan_free = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    assert_eq!(
        fan_free
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        "a nonzero scheduled flow starts with no declared mechanical direction"
    );
    let fan_free_conductance = ventilation_conductance(&mut fan_free);
    assert!(fan_free_conductance > 0.0);

    let mut dwelling = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    let fan = live_ventilation_fan(&dwelling, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    dwelling
        .add_equipment(fan)
        .expect("the HRV joins the live roster");
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced
    );
    let live_conductance = ventilation_conductance(&mut dwelling);
    assert!(
        (live_conductance - 0.25 * fan_free_conductance).abs() <= 1e-9 * fan_free_conductance,
        "a 0.75-recovery HRV must leave 25% of the fan-free sensible ventilation conductance: \
         {live_conductance} vs {}",
        0.25 * fan_free_conductance
    );

    let mut fresh = Dwelling::from_toml_config(&path).expect("fresh scheduled dwelling builds");
    let fresh_fan = live_ventilation_fan(&fresh, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    fresh
        .add_equipment(fresh_fan)
        .expect("the fresh HRV joins the roster");
    let fresh_conductance = ventilation_conductance(&mut fresh);
    assert_eq!(
        live_conductance.to_bits(),
        fresh_conductance.to_bits(),
        "the live HRV addition must match a freshly built HRV dwelling"
    );

    let mut removed = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    let removed_fan = live_ventilation_fan(&removed, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    removed
        .add_equipment(removed_fan)
        .expect("the removable HRV joins the roster");
    removed
        .remove_equipment("LivingFan")
        .expect("the live fan leaves the roster");
    assert_eq!(
        removed
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        "removing the last fan restores the scheduled-flow unknown baseline"
    );
    let removed_conductance = ventilation_conductance(&mut removed);
    assert_eq!(
        removed_conductance.to_bits(),
        fan_free_conductance.to_bits(),
        "removing the HRV restores 100% of the fan-free sensible ventilation conductance"
    );
}

#[test]
fn live_ventilation_fan_replacement_updates_the_thermal_recovery_model() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let replacement = live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "hrv", Some(0.75));
    dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("the only fan can change recovery type on replacement");

    let ventilation = &dwelling.thermal_solver().config().ventilation;
    assert!(
        ventilation.balanced,
        "the replacement HRV must enable the envelope's balanced recovery path"
    );
    assert_eq!(ventilation.sensible_recovery_efficiency, 0.75);
    assert_eq!(
        ventilation.mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced
    );
}

#[test]
fn live_ventilation_fan_addition_enforces_shared_physics_and_single_recovery_core() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let mixed = live_ventilation_fan(&dwelling, "SunroomHrv", ZoneId(2), "hrv", Some(0.75));
    let err = dwelling
        .add_equipment(mixed)
        .expect_err("mixing an exhaust fan and an HRV across zones must fail closed");
    assert!(
        err.to_string()
            .contains("must share one balanced, direction, and recovery configuration"),
        "the rejection names the shared-physics rule: {err}"
    );

    let replacement = live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "hrv", Some(0.75));
    dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("replacing the only fan with an HRV must not collide with the evicted unit");
    let second_recovery =
        live_ventilation_fan(&dwelling, "SunroomHrv", ZoneId(2), "hrv", Some(0.75));
    let err = dwelling
        .add_equipment(second_recovery)
        .expect_err("a live second heat-recovery fan must fail closed");
    assert!(
        err.to_string().contains("at most one heat-recovery fan"),
        "the rejection names the single-recovery rule: {err}"
    );
}

fn config_with_manifest_ventilation_flow(
    fan_zone: &str,
    living_flow: Option<f64>,
    sunroom_flow: Option<f64>,
) -> DwellingConfig {
    let mut config = cz2a_config(4 * 3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='WholeVentilationFan'/>",
        &format!(
            "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"{fan_zone}\"/>"
        ),
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let mut manifest = living_sunroom_manifest(27.0);
    if let Some(flow) = living_flow {
        let volume = format!("volume_m3 = {CZ2A_LIVING_VOLUME_M3}");
        manifest = manifest.replace(
            &volume,
            &format!("{volume}\nventilation_flow_m3_s = {flow}"),
        );
    }
    if let Some(flow) = sunroom_flow {
        let volume = format!("volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}");
        manifest = manifest.replace(
            &volume,
            &format!("{volume}\nventilation_flow_m3_s = {flow}"),
        );
    }
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    config
}

#[test]
fn duplicate_manifest_flow_and_fan_fail_closed_identically_on_either_zone() {
    use hares_core::Dwelling;

    for (zone_key, fan_zone, living_flow, sunroom_flow) in [
        ("living", "living", Some(0.02), None),
        ("sunroom", "sunroom", None, Some(0.02)),
    ] {
        let config = config_with_manifest_ventilation_flow(fan_zone, living_flow, sunroom_flow);
        let err = Dwelling::from_config(config)
            .err()
            .expect("a duplicate positive manifest flow and fan must fail closed");
        let message = err.to_string();
        assert!(
            message.contains(zone_key)
                && message.contains("Ventilation Fan")
                && message.contains("already declares ventilation_flow_m3_s"),
            "the conflict names the zone, fan, and duplicate declaration: {message}"
        );
    }
}

#[test]
fn explicit_zero_manifest_flow_with_a_fan_is_not_a_conflict() {
    use hares_core::Dwelling;

    let config = config_with_manifest_ventilation_flow("living", Some(0.0), None);
    let dwelling = Dwelling::from_config(config)
        .expect("an explicit zero manifest flow contributes no competing physical flow");
    assert!(
        dwelling.thermal_solver().config().ventilation_flow_m3_s > 0.0,
        "the fan supplies the zone's physical flow"
    );
    assert!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .is_empty()
    );
}

#[test]
fn disjoint_manifest_flow_and_fan_declarations_are_zone_independent() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let living_fan = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "living",
        None,
        Some(0.02),
    ))
    .expect("living fan with a sunroom manifest flow builds");
    let living_fan_cfg = living_fan.thermal_solver().config();
    assert!(living_fan_cfg.ventilation_flow_m3_s > 0.0);
    assert_eq!(
        living_fan_cfg.ventilation.zone_flow_m3_s.get(&ZoneId(2)),
        Some(&0.02)
    );

    let sunroom_fan = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "sunroom",
        Some(0.02),
        None,
    ))
    .expect("sunroom fan with a living manifest flow builds");
    let sunroom_fan_cfg = sunroom_fan.thermal_solver().config();
    assert_eq!(sunroom_fan_cfg.ventilation_flow_m3_s, 0.02);
    let sunroom_flow = sunroom_fan_cfg
        .ventilation
        .zone_flow_m3_s
        .get(&ZoneId(2))
        .copied()
        .expect("the sunroom fan flow is recorded on its zone");
    assert!(sunroom_flow > 0.0);
}

#[test]
fn live_fan_mutation_preserves_manifest_flows_and_enforces_zone_exclusivity() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    // Case 1: fan on primary zone (living), static manifest flow on secondary zone (sunroom).
    let mut dwelling = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "living",
        None,
        Some(0.02),
    ))
    .expect("disjoint fan and manifest flow build");

    // Live add on a zone that already declares a static manifest flow must fail closed.
    let colliding =
        live_ventilation_fan(&dwelling, "SunroomExhaust", ZoneId(2), "exhaust only", None);
    let err = dwelling.add_equipment(colliding).expect_err(
        "adding a live fan to a zone with a manifest ventilation flow must fail closed",
    );
    assert!(
        err.to_string().contains("ventilation_flow_m3_s"),
        "the rejection names the manifest flow conflict: {err}"
    );

    let fan_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the fixture carries a fan");
    let colliding_replacement =
        live_ventilation_fan(&dwelling, &fan_name, ZoneId(2), "exhaust only", None);
    let err = match dwelling.replace_equipment(&fan_name, colliding_replacement) {
        Ok(_) => panic!("replacement must enforce the same manifest-zone exclusivity as addition"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("ventilation_flow_m3_s"),
        "the replacement rejection names the manifest flow conflict: {err}"
    );
    assert_eq!(
        dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == fan_name)
            .and_then(|equipment| equipment.descriptor().zone),
        Some(ZoneId(1)),
        "a rejected replacement leaves the original fan and zone binding unchanged"
    );

    // Removing the unrelated primary-zone fan must preserve the secondary zone's static flow.
    let removed = dwelling.remove_equipment(&fan_name).expect("fan removes");
    drop(removed);
    let cfg = dwelling.thermal_solver().config();
    assert_eq!(cfg.ventilation_flow_m3_s, 0.0);
    assert_eq!(
        cfg.ventilation.zone_flow_m3_s.get(&ZoneId(2)),
        Some(&0.02),
        "removing a fan on another zone must preserve the sunroom's static manifest ventilation flow"
    );

    // Building-state restore must retain the target's preserved static manifest flow.
    let mut donor = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "living",
        None,
        Some(0.02),
    ))
    .expect("donor builds");
    donor.step().expect("donor steps");
    let checkpoint = donor.save_checkpoint().expect("donor checkpoints");
    dwelling
        .restore_building_state(&checkpoint)
        .expect("restore_building_state succeeds");
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&ZoneId(2)),
        Some(&0.02),
        "restore_building_state must retain the static manifest ventilation flow"
    );

    // Case 2: static manifest flow on primary zone (living), fan on secondary zone (sunroom).
    let mut primary_manifest = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "sunroom",
        Some(0.02),
        None,
    ))
    .expect("primary manifest flow and secondary fan build");
    let primary_colliding = live_ventilation_fan(
        &primary_manifest,
        "LivingExhaust",
        ZoneId(1),
        "exhaust only",
        None,
    );
    let err = primary_manifest
        .add_equipment(primary_colliding)
        .expect_err("adding a live fan to the primary zone with a manifest flow must fail closed");
    assert!(
        err.to_string().contains("ventilation_flow_m3_s"),
        "the primary-zone rejection names the manifest flow conflict: {err}"
    );
    let sunroom_fan = primary_manifest
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the fixture carries the sunroom fan");
    let removed = primary_manifest
        .remove_equipment(&sunroom_fan)
        .expect("sunroom fan removes");
    drop(removed);
    assert_eq!(
        primary_manifest
            .thermal_solver()
            .config()
            .ventilation_flow_m3_s,
        0.02,
        "removing the secondary-zone fan must preserve the primary zone's static manifest flow"
    );
}

#[test]
fn single_zone_unbound_fan_addition_enforces_manifest_flow_exclusivity() {
    use hares_core::Dwelling;

    let mut config = cz2a_config(4 * 3600, 900, None);
    let xml = cz2a_xml_text();
    let fan_start = xml.find("<VentilationFan>").expect("fixture fan opens");
    let fan_end =
        xml.find("</VentilationFan>").expect("fixture fan closes") + "</VentilationFan>".len();
    config.hpxml = InputSource::Text(std::sync::Arc::from(format!(
        "{}{}",
        &xml[..fan_start],
        &xml[fan_end..]
    )));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_THREE_ZONE_TOTAL_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_TOTAL_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
ventilation_flow_m3_s = 0.02

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 1.0
"#
    ))));
    let mut dwelling = Dwelling::from_config(config).expect("single-zone manifest builds");
    assert!(!dwelling.thermal_solver().is_multi_zone());
    assert_eq!(
        dwelling.thermal_solver().config().ventilation_flow_m3_s,
        0.02
    );

    use hares_equipment::{EquipmentConfig, EquipmentRegistry, VentilationConfig};
    let ventilation: VentilationConfig = serde_json::from_value(serde_json::json!({
        "flow_rate_m3_s": 0.03,
        "fan_power_w": 20.0,
        "ventilation_type": "exhaust only",
        "balanced": false
    }))
    .expect("the unbound fan payload is valid");
    let fan_config = EquipmentConfig::from_typed(
        "UnboundFan".to_string(),
        "Ventilation Fan".to_string(),
        ventilation,
    )
    .expect("the unbound fan config builds");
    let fan = EquipmentRegistry::new()
        .create("Ventilation Fan", fan_config.clone())
        .expect("the unbound fan constructs");
    let err = dwelling.add_uninitialized_equipment(fan).expect_err(
        "an unbound fan targets the primary zone and must collide with its static flow",
    );
    assert!(
        err.to_string().contains("ventilation_flow_m3_s"),
        "the single-zone rejection names the manifest flow conflict: {err}"
    );
    assert_eq!(
        dwelling.thermal_solver().config().ventilation_flow_m3_s,
        0.02,
        "the rejected addition leaves the static primary flow unchanged"
    );
}

#[test]
fn removed_spec_backed_fan_rejoins_with_its_roster_physics_and_rated_flow() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling = Dwelling::from_config(config_with_manifest_ventilation_flow(
        "living",
        None,
        Some(0.02),
    ))
    .expect("disjoint fan and manifest flow build");
    let fan_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the fixture carries a fan");
    let rated_flow = dwelling.thermal_solver().config().ventilation_flow_m3_s;

    let removed = dwelling.remove_equipment(&fan_name).expect("fan removes");
    assert!(
        removed.ventilation_roster_physics().is_some(),
        "the detached spec-backed fan retains the physics its re-entry validation needs"
    );
    dwelling
        .add_equipment(removed)
        .expect("the detached fan rejoins through the production roster entrance");

    let config = dwelling.thermal_solver().config();
    assert_eq!(config.ventilation_flow_m3_s, rated_flow);
    assert_eq!(
        config.ventilation.zone_flow_m3_s.get(&ZoneId(2)),
        Some(&0.02),
        "re-adding the fan must not disturb the unrelated static manifest flow"
    );
}
