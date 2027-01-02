//! Env-gated restore prepare and doorway validation measurement.
//!
//! `HARES_FLEET_RESTORE_TIMING_ONCE=1` measures the staged restore preparation
//! against the former clone-based staging work (a full solver clone beside
//! the duplicate validation), the doorway validation path
//! against an otherwise-identical three-zone fixture without a doorway, and
//! both whole-dwelling restore entry points. Every value is a median of
//! repeated single-call timings taken in this fresh process; nothing here
//! asserts a wall-clock threshold, and the recorded values are published in
//! `docs/fleet-performance-measurements.md`.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use hares_core::{Dwelling, DwellingCheckpoint};
use hares_input::InputSource;

use crate::common;

#[path = "../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

const WARMUP: usize = 5;
const ITERS: usize = 101;

/// Whether the restore timing one-shot mode is requested.
pub fn restore_timing_requested() -> bool {
    std::env::var("HARES_FLEET_RESTORE_TIMING_ONCE").is_ok()
}

pub fn run_restore_timing_once() {
    let temp = tempfile::tempdir().expect("restore timing directory");
    run_base_timing(temp.path());
    run_doorway_timing();
}

fn measure_ns<T>(mut operation: impl FnMut() -> T) -> u64 {
    for _ in 0..WARMUP {
        drop(black_box(operation()));
    }
    let mut samples = Vec::with_capacity(ITERS);
    for _ in 0..ITERS {
        let started = Instant::now();
        let value = operation();
        let elapsed = started.elapsed().as_nanos();
        black_box(&value);
        drop(value);
        samples.push(elapsed);
    }
    samples.sort_unstable();
    samples[samples.len() / 2] as u64
}

fn measure_ns_with_setup<S, T>(
    mut setup: impl FnMut() -> S,
    mut operation: impl FnMut(S) -> T,
) -> u64 {
    for _ in 0..WARMUP {
        let argument = setup();
        drop(black_box(operation(argument)));
    }
    let mut samples = Vec::with_capacity(ITERS);
    for _ in 0..ITERS {
        let argument = setup();
        let started = Instant::now();
        let value = operation(argument);
        let elapsed = started.elapsed().as_nanos();
        black_box(&value);
        drop(value);
        samples.push(elapsed);
    }
    samples.sort_unstable();
    samples[samples.len() / 2] as u64
}

fn old_thermal_stage_ns(source: &Dwelling, checkpoint: &DwellingCheckpoint) -> u64 {
    let solver = source.thermal_solver();
    measure_ns(|| {
        let mut restored = solver.clone();
        solver
            .validate_snapshot(&checkpoint.thermal)
            .expect("the timing fixture's snapshot validates");
        restored
            .restore_state(&checkpoint.thermal)
            .expect("the timing fixture's clone restores");
        restored
    })
}

fn run_base_timing(dir: &std::path::Path) {
    let mut configs = common::snapshot_configs(dir, 1, false, common::FAST_ARM.profile);
    let config = configs.remove(0);
    let target_config = config.clone();
    let mut source = Dwelling::from_config(config).expect("the base timing source builds");
    common::step_dwellings(
        std::slice::from_mut(&mut source),
        common::SNAPSHOT_STEPS,
        "base timing",
    );
    let checkpoint = source.save_checkpoint().expect("the base checkpoint saves");
    let mut target =
        Dwelling::from_config(target_config.clone()).expect("the base timing target builds");

    let clone_ns = measure_ns(|| source.thermal_solver().clone());
    let validate_ns = measure_ns(|| {
        source
            .thermal_solver()
            .validate_snapshot(&checkpoint.thermal)
            .expect("the base snapshot validates")
    });
    let old_stage_ns = old_thermal_stage_ns(&source, &checkpoint);
    let prepare_ns = measure_ns(|| {
        source
            .thermal_solver()
            .prepare_restore(&checkpoint.thermal)
            .expect("the base snapshot prepares")
    });
    let mut staged_solver = source.thermal_solver().clone();
    let prepare_commit_ns = measure_ns(|| {
        let prepared = staged_solver
            .prepare_restore(&checkpoint.thermal)
            .expect("the base snapshot prepares");
        staged_solver.commit_restore(prepared);
    });
    let load_checkpoint_ns = measure_ns_with_setup(
        || checkpoint.clone(),
        |cp| {
            target
                .load_checkpoint(cp)
                .expect("the base full restore succeeds")
        },
    );
    let mut building_target =
        Dwelling::from_config(target_config).expect("the base building restore target builds");
    let restore_building_ns = measure_ns_with_setup(
        || checkpoint.clone(),
        |cp| {
            building_target
                .restore_building_state(&cp)
                .expect("the base building restore succeeds")
        },
    );

    println!(
        "fleet_restore_timing[base] clone_ns={clone_ns} validate_snapshot_ns={validate_ns} \
         old_thermal_stage_ns={old_stage_ns} new_thermal_prepare_ns={prepare_ns} \
         new_thermal_prepare_commit_ns={prepare_commit_ns} full_restore_ns={load_checkpoint_ns} \
         building_restore_ns={restore_building_ns}"
    );
}

fn plain_multizone_config() -> hares_core::DwellingConfig {
    let mut config = multizone_fixture::multizone_config(4, false, Vec::new());
    let manifest = match config.zone_manifest.take() {
        Some(InputSource::Text(text)) => text,
        other => panic!("the multizone fixture must carry a text manifest: {other:?}"),
    };
    let doorway_start = manifest
        .find("[[doorways]]")
        .expect("the fixture carries a doorway table");
    let next_table = manifest
        .find("[[hvac_bindings]]")
        .expect("the fixture carries the table after doorways");
    assert!(doorway_start < next_table);
    let stripped = format!("{}{}", &manifest[..doorway_start], &manifest[next_table..]);
    config.zone_manifest = Some(InputSource::Text(Arc::from(stripped)));
    config
}

fn run_doorway_timing() {
    let config = multizone_fixture::multizone_config(4, false, Vec::new());
    let target_config = config.clone();
    let mut source = Dwelling::from_config(config).expect("the doorway source builds");
    common::step_dwellings(std::slice::from_mut(&mut source), 3, "doorway timing");
    let checkpoint = source
        .save_checkpoint()
        .expect("the doorway checkpoint saves");
    let mut target = Dwelling::from_config(target_config).expect("the doorway target builds");

    let plain_config = plain_multizone_config();
    let mut plain_source =
        Dwelling::from_config(plain_config).expect("the plain three-zone source builds");
    common::step_dwellings(
        std::slice::from_mut(&mut plain_source),
        3,
        "plain three-zone control",
    );
    let plain_checkpoint = plain_source
        .save_checkpoint()
        .expect("the plain three-zone checkpoint saves");

    let clone_ns = measure_ns(|| source.thermal_solver().clone());
    let validate_ns = measure_ns(|| {
        source
            .thermal_solver()
            .validate_snapshot(&checkpoint.thermal)
            .expect("the doorway snapshot validates")
    });
    let plain_validate_ns = measure_ns(|| {
        plain_source
            .thermal_solver()
            .validate_snapshot(&plain_checkpoint.thermal)
            .expect("the plain three-zone snapshot validates")
    });
    let old_stage_ns = old_thermal_stage_ns(&source, &checkpoint);
    let prepare_ns = measure_ns(|| {
        source
            .thermal_solver()
            .prepare_restore(&checkpoint.thermal)
            .expect("the doorway snapshot prepares")
    });
    let mut staged_solver = source.thermal_solver().clone();
    let prepare_commit_ns = measure_ns(|| {
        let prepared = staged_solver
            .prepare_restore(&checkpoint.thermal)
            .expect("the doorway snapshot prepares");
        staged_solver.commit_restore(prepared);
    });
    let load_checkpoint_ns = measure_ns_with_setup(
        || checkpoint.clone(),
        |cp| {
            target
                .load_checkpoint(cp)
                .expect("the doorway full restore succeeds")
        },
    );
    let mut building_target =
        Dwelling::from_config(multizone_fixture::multizone_config(4, false, Vec::new()))
            .expect("the doorway building restore target builds");
    let restore_building_ns = measure_ns_with_setup(
        || checkpoint.clone(),
        |cp| {
            building_target
                .restore_building_state(&cp)
                .expect("the doorway building restore succeeds")
        },
    );
    println!(
        "fleet_restore_timing[doorway] clone_ns={clone_ns} validate_snapshot_ns={validate_ns} \
         plain_three_zone_validate_snapshot_ns={plain_validate_ns} \
         old_thermal_stage_ns={old_stage_ns} new_thermal_prepare_ns={prepare_ns} \
         new_thermal_prepare_commit_ns={prepare_commit_ns} full_restore_ns={load_checkpoint_ns} \
         building_restore_ns={restore_building_ns}"
    );
}
