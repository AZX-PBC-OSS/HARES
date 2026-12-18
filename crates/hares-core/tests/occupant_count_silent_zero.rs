//! Regression tests for occupant count silently returning 0.0 when
//! the schedule domain payload is absent at step time.
//!
//! ## What the bug was
//!
//! `apply_occupancy_gains()` in `dwelling/mod.rs` called `.unwrap_or(0.0)` on
//! the schedule-domain payload lookup.  When no SCHEDULE_DOMAIN_ID update was
//! present in `latest_env`, the dwelling computed zero occupants and deposited
//! zero internal gains — indistinguishable from "the schedule says 0 occupants
//! this hour".  No warning, no error, no diagnostic.
//!
//! ## What the fix does
//!
//! 1. Construction-time validation rejects dwellings that configure an Occupancy
//!    spec but have no occupancy column in the schedule.
//! 2. The `occupants_present: false` flag (default true) on synthetic TOML
//!    schedule configs tells the builder to skip the occupancy schedule
//!    column entirely for legitimately unoccupied dwellings (e.g. BESTEST).
//! 3. The hot-path `.unwrap_or(0.0)` is replaced by `.expect()` — absence at
//!    step time is a programming error because construction validated the
//!    schedule domain exists.
//!
//! It also pins the runtime occupancy multiplier's count parity across
//! deposited gains, telemetry, `OccupantsPresent`, and checkpoint/building
//! restore.

use std::path::PathBuf;

use hares_core::Dwelling;

/// A fixture with `occupants_present = false` must build successfully and
/// step without error.  This is the "legitimately unoccupied" path for
/// BESTEST base cases.
#[test]
fn unoccupied_dwelling_builds_and_steps() {
    let base_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
    let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
        .expect("BESTEST 600 (occupants_present = false) must build");
    let result = dwelling.step();
    assert!(
        result.is_ok(),
        "unoccupied dwelling must step without error: {:?}",
        result.err()
    );
}

/// BESTEST 600 with `occupants_present = false` has no occupancy schedule
/// column and no Occupancy equipment spec.  Construction must succeed
/// without error — this exercises the path where neither an occupancy
/// schedule column nor an Occupancy spec is configured.
#[test]
fn no_occupancy_spec_and_no_column_builds() {
    let base_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
    let result = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()));
    assert!(
        result.is_ok(),
        "BESTEST 600 (no spec, no column) must build: {:?}",
        result.err()
    );
}

fn write_occupancy_dwelling(dir: &std::path::Path, occupancy: f64) -> PathBuf {
    let path = dir.join(format!("occupancy-{occupancy}.toml"));
    let toml = format!(
        r#"building_id = 1

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = {occupancy}
"#
    );
    std::fs::write(&path, toml).expect("write occupancy dwelling TOML");
    path
}

/// The runtime occupancy multiplier scales the telemetry count and the
/// `OccupantsPresent` observation channel identically through a real step.
#[test]
fn occupancy_multiplier_scales_telemetry_and_observation_through_a_step() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = write_occupancy_dwelling(dir.path(), 0.5);

    let cases: [(f64, f64); 5] = [(0.0, 0.0), (0.5, 0.25), (1.0, 0.5), (1.5, 0.75), (2.0, 1.0)];
    for (multiplier, expected_count) in cases {
        let mut dwelling = Dwelling::from_toml_config(&path).expect("build dwelling");
        assert_eq!(
            dwelling.occupancy_multiplier(),
            1.0,
            "a fresh dwelling defaults to 1.0"
        );
        dwelling
            .set_occupancy_multiplier(multiplier)
            .expect("valid multiplier");
        dwelling.step().expect("the dwelling steps");

        let telemetry = dwelling.telemetry().expect("telemetry");
        assert_eq!(
            telemetry.occupants_present.to_bits(),
            expected_count.to_bits(),
            "multiplier {multiplier}: telemetry occupants_present"
        );
        let plan = dwelling
            .observation_plan(&["occupants_present".to_string()])
            .expect("occupants_present plan");
        let mut observed = [f64::NAN];
        dwelling
            .observe_into(&plan, &mut observed)
            .expect("observe occupants_present");
        assert_eq!(
            observed[0].to_bits(),
            expected_count.to_bits(),
            "multiplier {multiplier}: OccupantsPresent observation"
        );
    }
}

/// The occupancy multiplier rides the checkpoint through `load_checkpoint`
/// and is rejected when malformed before any restore mutation; a
/// building-state restore keeps the new segment's default.
#[test]
fn occupancy_multiplier_checkpoint_and_building_restore() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = write_occupancy_dwelling(dir.path(), 0.5);

    let mut donor = Dwelling::from_toml_config(&path).expect("build donor");
    donor
        .set_occupancy_multiplier(2.0)
        .expect("donor multiplier");
    donor.step().expect("donor step");
    let checkpoint = donor.save_checkpoint().expect("save checkpoint");
    assert_eq!(
        checkpoint.format_version,
        hares_core::CHECKPOINT_VERSION,
        "checkpoint version"
    );
    assert_eq!(checkpoint.occupancy_multiplier, 2.0);

    let mut restored = Dwelling::from_toml_config(&path).expect("build restore target");
    restored
        .set_occupancy_multiplier(0.5)
        .expect("target multiplier");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("load checkpoint");
    assert_eq!(
        restored.occupancy_multiplier(),
        2.0,
        "load_checkpoint replaces the live multiplier"
    );
    restored.step().expect("restored step");
    assert_eq!(
        restored
            .telemetry()
            .expect("telemetry")
            .occupants_present
            .to_bits(),
        1.0_f64.to_bits(),
        "the restored step scales the schedule by the restored multiplier"
    );

    let mut segment = Dwelling::from_toml_config(&path).expect("build segment");
    assert_eq!(
        segment.occupancy_multiplier(),
        1.0,
        "the new segment starts at the default"
    );
    segment
        .restore_building_state(&checkpoint)
        .expect("restore building state");
    assert_eq!(
        segment.occupancy_multiplier(),
        1.0,
        "restore_building_state preserves the new segment's default"
    );
    segment.step().expect("segment step");
    assert_eq!(
        segment
            .telemetry()
            .expect("telemetry")
            .occupants_present
            .to_bits(),
        0.5_f64.to_bits(),
        "the segment step uses its own default multiplier"
    );

    let mut malformed = checkpoint;
    malformed.occupancy_multiplier = -1.0;
    let mut untouched = Dwelling::from_toml_config(&path).expect("build target");
    assert!(
        untouched.load_checkpoint(malformed.clone()).is_err(),
        "a negative checkpoint multiplier must fail closed"
    );
    assert_eq!(untouched.occupancy_multiplier(), 1.0);
    assert!(
        untouched.restore_building_state(&malformed).is_err(),
        "a negative checkpoint multiplier rejects a building restore"
    );
    assert_eq!(untouched.occupancy_multiplier(), 1.0);
}
