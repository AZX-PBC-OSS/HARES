//! Unified regression runner.
//!
//! Each release-gate sub-suite is its own `#[test]` so cargo-nextest runs
//! the independent checks in parallel instead of serially inside one test.

mod aggregation_check;
mod checkpoint_restart;
mod determinism;
mod fleet_scale;
mod helpers;
mod multi_instance;

/// Run one sub-suite and panic with its labelled failures, so a failure
/// names the suite and every detail it collected.
fn run_suite(suite: &'static str, check: fn() -> Result<(), Vec<String>>) {
    if let Err(details) = check() {
        let report = details
            .iter()
            .map(|detail| format!("[{suite}] {detail}"))
            .collect::<Vec<_>>()
            .join("\n");
        panic!(
            "{suite} regression had {} failure(s):\n{report}",
            details.len()
        );
    }
}

#[test]
fn regression_determinism() {
    run_suite("determinism", determinism::run_determinism_checks);
}

#[test]
fn regression_fleet_scale() {
    run_suite("fleet_scale", fleet_scale::run_fleet_scale_check);
}

#[test]
fn regression_checkpoint_restart() {
    run_suite(
        "checkpoint_restart",
        checkpoint_restart::run_checkpoint_restart_check,
    );
}

#[test]
fn regression_checkpoint_version_rejection() {
    run_suite(
        "checkpoint_version_rejection",
        checkpoint_restart::run_per_equipment_version_rejection_regression,
    );
}

#[test]
fn regression_checkpoint_integrity() {
    run_suite(
        "checkpoint_integrity",
        checkpoint_restart::run_checkpoint_integrity_roundtrip,
    );
}

#[test]
fn regression_checkpoint_sha256_corruption() {
    run_suite(
        "checkpoint_sha256_corruption",
        checkpoint_restart::run_checkpoint_sha256_corruption_regression,
    );
}

#[test]
fn regression_equipment_crc_corruption() {
    run_suite(
        "equipment_crc_corruption",
        checkpoint_restart::run_equipment_crc_corruption_regression,
    );
}

#[test]
fn regression_actor_state_checkpoint() {
    run_suite(
        "actor_state_checkpoint",
        checkpoint_restart::run_actor_state_checkpoint_roundtrip,
    );
}

#[test]
fn regression_multi_instance() {
    run_suite("multi_instance", multi_instance::run_multi_instance_check);
}

#[test]
fn regression_aggregation_check() {
    run_suite(
        "aggregation_check",
        aggregation_check::run_aggregation_check,
    );
}
