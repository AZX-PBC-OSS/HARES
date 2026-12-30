//! Command-line guards: compare, delta and compare-all detect a
//! header/manifest physics-profile mismatch before running a simulation.

mod common;

use std::path::PathBuf;

use frame_golden::capture;

/// Writes a manifest whose home inputs do not exist (so any attempt to run
/// fails with a construction error) beside a golden header carrying a
/// different physics profile. The only successful guard is the profile
/// check before the run.
fn mismatched_dwelling(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let manifest_path = dir.path().join("profile_mismatch.toml");
    let manifest = common::dwelling_manifest().replace(
        "tests/fixtures/parity/cz4a_ashp_hpwh/building.xml",
        "tests/fixtures/does-not-exist/building.xml",
    );
    std::fs::write(&manifest_path, manifest).unwrap();
    let golden_path = capture::committed_golden_path(&manifest_path);
    let mut golden = common::golden_doc(std::collections::BTreeMap::new());
    golden.physics_profile = hares_input::PhysicsProfile::Fast;
    std::fs::write(&golden_path, golden.to_bytes().unwrap()).unwrap();
    (manifest_path, golden_path)
}

fn frame_golden_command() -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_frame_golden"));
    command.current_dir(env!("CARGO_MANIFEST_DIR"));
    command
}

fn assert_profile_mismatch_output(text: &str, golden_path: &std::path::Path) {
    assert!(
        text.contains("physics profile mismatch"),
        "the error names the mismatch: {text}"
    );
    assert!(
        text.contains(&golden_path.display().to_string()),
        "the error names the golden path: {text}"
    );
    assert!(
        text.contains("fast") && text.contains("accurate"),
        "the error names both profiles: {text}"
    );
    assert!(
        !text.contains("construction failed") && !text.contains("simulation failed"),
        "the run must not start before the profile check: {text}"
    );
}

#[test]
fn compare_and_delta_fail_on_profile_mismatch_before_running() {
    for command in ["compare", "delta"] {
        let dir = tempfile::tempdir().unwrap();
        let (manifest_path, golden_path) = mismatched_dwelling(&dir);
        let output = frame_golden_command()
            .arg(command)
            .arg(&manifest_path)
            .output()
            .expect("frame_golden runs");
        assert!(
            !output.status.success(),
            "{command} must fail on a profile mismatch"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_profile_mismatch_output(&stderr, &golden_path);
    }
}

#[test]
fn compare_all_reports_profile_mismatch_before_running() {
    let dir = tempfile::tempdir().unwrap();
    let (_manifest_path, golden_path) = mismatched_dwelling(&dir);
    let output = frame_golden_command()
        .arg("compare-all")
        .arg(dir.path())
        .output()
        .expect("frame_golden runs");
    assert!(
        !output.status.success(),
        "compare-all must fail when a fixture mismatches its profile"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_profile_mismatch_output(&stdout, &golden_path);
}

#[test]
fn materialize_command_fails_on_profile_mismatch_before_running() {
    let dir = tempfile::tempdir().unwrap();
    let (manifest_path, golden_path) = mismatched_dwelling(&dir);
    let output = frame_golden_command()
        .arg("materialize")
        .arg(&manifest_path)
        .output()
        .expect("frame_golden runs");
    assert!(
        !output.status.success(),
        "materialize must fail on a profile mismatch"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_profile_mismatch_output(&stderr, &golden_path);
}
