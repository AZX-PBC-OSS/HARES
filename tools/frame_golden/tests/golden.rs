//! Golden-document acceptance tests: one capture's bytes are stable across
//! captures, and a one-day manifest captured into a temporary directory
//! compares identical against a fresh run.

mod common;

use std::path::PathBuf;

use arrow::array::{Float64Array, Int64Array};

use frame_golden::adapter::{RunOutput, RunRequest};
use frame_golden::capture;
use frame_golden::compare::{compare_run, delta_run};
use frame_golden::manifest::{GoldenManifest, repo_root};
use hares_core::{RunHealth, WarmupOutcome};

/// A one-day, hourly manifest against the cz4a parity fixture: 24 rows,
/// master seed 0, the warm-up disabled (`warmup = "disabled"` runs no
/// warm-up).
///
/// The feature set names the running binary's own: these tests exercise
/// capture stability and the round trip, not the feature gate, so the
/// manifest must be accepted whatever the build flags.
fn one_day_manifest() -> String {
    let features = frame_golden::manifest::running_features()
        .into_iter()
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
kind = "dwelling"
features = [{features}]
defaults = "python/hares/defaults"

[simulation]
physics_profile = "accurate"
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 3600
master_seed = 0
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"

[[home]]
bldg_id = 1
hpxml = "tests/fixtures/parity/cz4a_ashp_hpwh/building.xml"
schedule = "tests/fixtures/parity/cz4a_ashp_hpwh/schedule.csv"
weather = "data/examples/USA_CO_Denver.epw"
overrides = {{}}
"#
    )
}

fn write_manifest(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("one_day.toml");
    std::fs::write(&path, one_day_manifest()).unwrap();
    path
}

fn run_products(manifest_path: &std::path::Path) -> frame_golden::RunProducts {
    let manifest = GoldenManifest::load(manifest_path).unwrap();
    frame_golden::adapter::run(RunRequest {
        repo_root: &repo_root(manifest_path),
        manifest: &manifest,
        output: RunOutput::Full,
        duration_override_s: None,
    })
    .unwrap()
}

/// The one-day manifest with `metrics = true`, so the run flattens a
/// metrics row the seasonal-efficiency keys can be asserted against.
fn one_day_manifest_with_metrics() -> String {
    one_day_manifest().replace("master_seed = 0\n", "master_seed = 0\nmetrics = true\n")
}

/// The flattened metrics row carries the seasonal-efficiency keys the
/// golden re-capture relies on: removing any of them would silently drop
/// the field from every re-captured golden.
#[test]
fn flattened_metrics_row_carries_seasonal_efficiency_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one_day_metrics.toml");
    std::fs::write(&path, one_day_manifest_with_metrics()).unwrap();

    let products = run_products(&path);
    let row = products
        .metrics_rows
        .first()
        .expect("the run requested metrics and flattened one row");
    for key in [
        "efficiency.hvac_cooling_seasonal_eer",
        "efficiency.hvac_heating_runtime_fraction",
        "efficiency.hvac_cooling_runtime_fraction",
    ] {
        assert!(
            row.contains_key(key),
            "the flattened metrics row must carry {key}"
        );
    }
}

#[test]
fn golden_json_is_byte_stable() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = write_manifest(&dir);

    let first = capture::capture(&manifest_path, &repo_root(&manifest_path), None).unwrap();
    let first_bytes = std::fs::read(&first.golden_path).unwrap();

    let second = capture::capture(&manifest_path, &repo_root(&manifest_path), None).unwrap();
    let second_bytes = std::fs::read(&second.golden_path).unwrap();

    assert_eq!(
        first_bytes, second_bytes,
        "two captures of one run must write identical bytes"
    );
    // Stable field order, visible provenance: the document parses and pins the
    // feature set and defaults directory it was captured under. The feature
    // set is the running binary's, matching the manifest.
    assert_eq!(
        first.doc.features,
        frame_golden::manifest::running_features()
    );
    assert_eq!(first.doc.defaults_dir, "python/hares/defaults");
    assert_eq!(
        first.doc.physics_profile,
        hares_input::PhysicsProfile::Accurate
    );
    let header: serde_json::Value = serde_json::from_slice(&first_bytes).unwrap();
    assert_eq!(header["physics_profile"], "accurate");
}

/// A fast-profile manifest carries its profile into the captured header:
/// the document does not hard-code accurate.
#[test]
fn capture_writes_explicit_fast_profile_from_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("one_day_fast.toml");
    let text = one_day_manifest().replace(
        "physics_profile = \"accurate\"",
        "physics_profile = \"fast\"",
    );
    std::fs::write(&manifest_path, text).unwrap();

    let captured = capture::capture(&manifest_path, &repo_root(&manifest_path), None).unwrap();
    assert_eq!(
        captured.doc.physics_profile,
        hares_input::PhysicsProfile::Fast
    );
    let bytes = std::fs::read(&captured.golden_path).unwrap();
    let header: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(header["physics_profile"], "fast");
}

/// The golden header requires an explicit physics_profile: a document
/// missing the field or carrying an unknown token is rejected, not
/// defaulted.
#[test]
fn golden_doc_requires_explicit_known_physics_profile() {
    let doc = common::golden_doc(std::collections::BTreeMap::new());
    let mut value = serde_json::to_value(&doc).unwrap();

    let mut missing = value.clone();
    missing.as_object_mut().unwrap().remove("physics_profile");
    let error = frame_golden::GoldenDoc::from_bytes(&serde_json::to_vec(&missing).unwrap())
        .expect_err("a golden without physics_profile must be rejected");
    assert!(
        error.to_string().contains("physics_profile"),
        "the error names the missing field: {error}"
    );

    value["physics_profile"] = serde_json::json!("turbo");
    let error = frame_golden::GoldenDoc::from_bytes(&serde_json::to_vec(&value).unwrap())
        .expect_err("an unknown physics profile token must be rejected");
    let message = error.to_string();
    assert!(
        message.contains("accurate") && message.contains("fast"),
        "the error names both valid tokens: {message}"
    );

    for token in ["accurate", "fast"] {
        let mut parsed = serde_json::to_value(&doc).unwrap();
        parsed["physics_profile"] = serde_json::json!(token);
        frame_golden::GoldenDoc::from_bytes(&serde_json::to_vec(&parsed).unwrap())
            .unwrap_or_else(|error| panic!("{token} must deserialize: {error}"));
    }
}

/// A header/manifest profile mismatch fails materialize before the run and
/// before any frame output is written, naming the golden path and both
/// profiles.
#[test]
fn materialize_rejects_profile_mismatch_before_run_and_write() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("profile_mismatch.toml");
    let manifest = one_day_manifest().replace(
        "tests/fixtures/parity/cz4a_ashp_hpwh/building.xml",
        "tests/fixtures/does-not-exist/building.xml",
    );
    std::fs::write(&manifest_path, manifest).unwrap();
    let golden_path = frame_golden::capture::committed_golden_path(&manifest_path);
    let mut golden = common::golden_doc(std::collections::BTreeMap::new());
    golden.physics_profile = hares_input::PhysicsProfile::Fast;
    std::fs::write(&golden_path, golden.to_bytes().unwrap()).unwrap();

    let frames_dir = dir.path().join("frames");
    let root = repo_root(&manifest_path);
    let result = capture::materialize(&manifest_path, &root, &frames_dir);
    let Err(error) = result else {
        panic!("a header/manifest profile mismatch must refuse to materialize");
    };
    match error {
        frame_golden::FrameGoldenError::PhysicsProfileMismatch {
            golden_path: named,
            header_profile,
            manifest_profile,
        } => {
            assert_eq!(named, golden_path);
            assert_eq!(header_profile, hares_input::PhysicsProfile::Fast);
            assert_eq!(manifest_profile, hares_input::PhysicsProfile::Accurate);
        }
        other => panic!("expected PhysicsProfileMismatch, got {other:?}"),
    }
    assert!(
        !frames_dir.exists(),
        "no frame output may be written on a profile mismatch"
    );
}

#[test]
fn capture_then_compare_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = write_manifest(&dir);
    let frames_dir = dir.path().join("frames");

    let captured = capture::capture(
        &manifest_path,
        &repo_root(&manifest_path),
        Some(&frames_dir),
    )
    .unwrap();

    // A fresh run against the captured golden: identical, through the
    // command layer's own composition so the digest check is exercised on
    // a matching tree too.
    let products = run_products(&manifest_path);
    let report = compare_run(
        "one_day",
        &captured.doc,
        &products,
        &None,
        Some(&frames_dir),
    )
    .unwrap();
    assert!(
        report.is_identical(),
        "round trip must be identical: {report:?}"
    );

    // The materialized frames from the capture verified against the
    // committed digests, so the row-level report was actually exercised:
    // a note would mean the row-level comparison never ran.
    assert!(report.row_mismatch.is_none());
    assert!(
        report.notes.is_empty(),
        "the row-level path must have run without a note: {report:?}"
    );

    // And the full products are on disk for delta.
    let delta = delta_run("one_day", &captured.doc, &frames_dir, &products, &None).unwrap();
    assert!(
        delta.is_identical(),
        "delta against itself must be empty: {delta:?}"
    );
}

/// A one-day, hourly manifest against the cz2a parity fixture, with the
/// warm-up setting passed through: the acceptance tests for the manifest's
/// `warmup` rule run the same inputs disabled and default.
fn cz2a_one_day_manifest(warmup_line: &str) -> String {
    let features = frame_golden::manifest::running_features()
        .into_iter()
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
kind = "dwelling"
features = [{features}]
defaults = "python/hares/defaults"

[simulation]
physics_profile = "accurate"
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 3600
master_seed = 0
{warmup_line}

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"

[[home]]
bldg_id = 1
hpxml = "tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"
schedule = "tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/schedule.csv"
weather = "data/examples/USA_CO_Denver.epw"
overrides = {{}}
"#
    )
}

fn run_cz2a_one_day(warmup_line: &str) -> RunHealth {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("cz2a_one_day.toml");
    std::fs::write(&manifest_path, cz2a_one_day_manifest(warmup_line)).unwrap();

    let products = run_products(&manifest_path);
    serde_json::from_value(products.health.expect("dwelling run records health")).unwrap()
}

#[test]
fn manifest_disabled_warmup_runs_no_warmup() {
    let health = run_cz2a_one_day("warmup = \"disabled\"");
    assert_eq!(
        health.warmup,
        WarmupOutcome::Disabled,
        "warmup = \"disabled\" must run no warm-up"
    );
}

#[test]
fn manifest_default_warmup_runs_warmup() {
    let health = run_cz2a_one_day("");
    assert!(
        matches!(health.warmup, WarmupOutcome::Ran { .. }),
        "the default warmup must run the warm-up: {:?}",
        health.warmup
    );
}

/// A one-day, hourly fleet manifest with two homes built from the same
/// resstock fixture and weighted 1.0 and 3.0: the manifest's weights must
/// be the weights the run reports, in home order, so the same building
/// twice is told apart by its weight rather than its identity.
fn weighted_fleet_manifest() -> String {
    let features = frame_golden::manifest::running_features()
        .into_iter()
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let home = |weight: f64| {
        format!(
            r#"
[[home]]
bldg_id = 2
hpxml = "tests/fixtures/resstock/2025.1/bldg0000002/home.xml"
schedule = "tests/fixtures/resstock/2025.1/bldg0000002/in.schedules.csv"
weather = "tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"
weight = {weight:.1}
overrides = {{}}
"#
        )
    };
    format!(
        r#"
kind = "fleet"
features = [{features}]
defaults = "python/hares/defaults"

[fleet]
frequency = "hourly"
selection = "verbosity-2"

[simulation]
physics_profile = "accurate"
start_time = "2018-01-01T00:00:00-05:00"
duration = 86400
time_res = 3600
master_seed = 0

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"
{}
{}
"#,
        home(1.0),
        home(3.0)
    )
}

#[test]
fn fleet_manifest_weights_reach_the_covered_weight() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("fleet_weights.toml");
    std::fs::write(&manifest_path, weighted_fleet_manifest()).unwrap();

    let products = run_products(&manifest_path);
    // The homes table: one row per home, in home order, each home's own
    // manifest weight.
    let homes = products
        .frames
        .get("homes")
        .expect("a fleet run produces a homes product");
    let batch = homes
        .batches
        .first()
        .expect("the homes product has a batch");
    let bldg_ids = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("bldg_id is an Int64 column");
    let weights = batch
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("weight is a Float64 column");
    assert_eq!(bldg_ids.len(), 2, "one homes row per home");
    assert_eq!(bldg_ids.value(0), 2, "rows are in home order");
    assert_eq!(bldg_ids.value(1), 2, "rows are in home order");
    assert_eq!(weights.value(0), 1.0, "the first home's weight");
    assert_eq!(weights.value(1), 3.0, "the second home's weight");

    // The covered weight: the weight behind the aggregate's cells, the
    // same shape as the aggregate. The two homes declare one column set,
    // so every cell carries both weights.
    let covered = products
        .frames
        .get("covered_weight")
        .expect("a fleet run produces a covered_weight product");
    let covered_batch = covered
        .batches
        .first()
        .expect("the covered weight has a batch");
    let covered_weights = covered_batch
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a covered weight cell is a Float64 column");
    assert_eq!(
        covered_batch.num_columns(),
        products
            .frames
            .get("aggregate")
            .and_then(|frame| frame.batches.first())
            .map(|batch| batch.num_columns())
            .expect("an aggregate product"),
        "the covered weight carries the aggregate's columns"
    );
    assert_eq!(
        covered_weights.value(0),
        4.0,
        "the cell's covered weight is both homes'"
    );
}

/// Runs git in the fixture repository `dir` with an empty configuration of
/// its own: the host's global and system configuration (a commit signer, a
/// hooks path) never reach the fixture, so its setup cannot fail on them.
fn git(dir: &std::path::Path, args: &[&str]) {
    let empty_config = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", empty_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

/// A capture's provenance describes the engine inputs: golden documents
/// another capture in the same session rewrote do not make the tree dirty,
/// while any other change does.
#[test]
fn golden_documents_do_not_dirty_the_capture_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    let golden_dir = root.join("tests/fixtures/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    std::fs::write(golden_dir.join("a.golden.json"), "{}\n").unwrap();
    std::fs::write(golden_dir.join("a.toml"), "kind = \"dwelling\"\n").unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );

    std::fs::write(golden_dir.join("a.golden.json"), "{\"recaptured\": true}\n").unwrap();
    assert_eq!(frame_golden::golden::git_info(root).1, Some(false));

    std::fs::write(golden_dir.join("a.toml"), "kind = \"fleet\"\n").unwrap();
    assert_eq!(frame_golden::golden::git_info(root).1, Some(true));
}
