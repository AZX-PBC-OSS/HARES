//! Assembled golden-fixture profile consistency: every committed manifest and
//! golden header loads through the production parsers and agrees on its
//! explicit physics profile before any run, digest, or frame write.

use std::path::{Path, PathBuf};

use frame_golden::capture::check_physics_profile;
use frame_golden::error::FrameGoldenError;
use frame_golden::golden::GoldenDoc;
use frame_golden::manifest::{GoldenManifest, list_manifests};
use hares_input::PhysicsProfile;

const FAST_MANIFESTS: [&str; 3] = [
    "fast_profile_dwelling_900s",
    "fast_profile_fleet_300s",
    "fast_profile_resstock_hourly",
];

fn committed_golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden")
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn load_manifest_and_golden(manifest_path: &Path) -> (GoldenManifest, PathBuf, GoldenDoc) {
    let manifest = GoldenManifest::load(manifest_path)
        .unwrap_or_else(|err| panic!("{} loads: {err}", manifest_path.display()));
    let golden_path = frame_golden::capture::committed_golden_path(manifest_path);
    let bytes = std::fs::read(&golden_path)
        .unwrap_or_else(|err| panic!("{} reads: {err}", golden_path.display()));
    let golden = GoldenDoc::from_bytes(&bytes)
        .unwrap_or_else(|err| panic!("{} parses: {err}", golden_path.display()));
    (manifest, golden_path, golden)
}

#[test]
fn physics_profile_of_every_committed_golden_manifest_matches_its_header() {
    let golden_dir = committed_golden_dir();
    let manifests = list_manifests(&golden_dir).expect("the committed manifests list");
    assert_eq!(
        manifests.len(),
        15,
        "all fifteen golden manifests are present"
    );

    let mut found_fast = Vec::new();
    for manifest_path in manifests {
        let name = stem(&manifest_path);
        let (manifest, golden_path, golden) = load_manifest_and_golden(&manifest_path);
        let expected = if FAST_MANIFESTS.contains(&name.as_str()) {
            found_fast.push(name.clone());
            PhysicsProfile::Fast
        } else {
            PhysicsProfile::Accurate
        };

        let manifest_profile = manifest
            .physics_profile()
            .unwrap_or_else(|err| panic!("{} declares a profile: {err}", manifest_path.display()));
        assert_eq!(
            manifest_profile,
            expected,
            "{} declares the explicit {expected:?} profile",
            manifest_path.display()
        );
        assert_eq!(
            golden.physics_profile,
            expected,
            "{} header records the explicit {expected:?} profile",
            golden_path.display()
        );
        check_physics_profile(&manifest, &golden_path, &golden)
            .unwrap_or_else(|err| panic!("{} matches its manifest: {err}", golden_path.display()));
    }

    found_fast.sort();
    let mut expected_fast = FAST_MANIFESTS.to_vec();
    expected_fast.sort();
    assert_eq!(
        found_fast, expected_fast,
        "the three representative Fast golden manifests are present"
    );
}

#[test]
fn fast_golden_manifests_reject_a_mismatched_header_profile() {
    let golden_dir = committed_golden_dir();
    for name in FAST_MANIFESTS {
        let manifest_path = golden_dir.join(format!("{name}.toml"));
        let (manifest, golden_path, mut golden) = load_manifest_and_golden(&manifest_path);
        golden.physics_profile = PhysicsProfile::Accurate;
        let error = check_physics_profile(&manifest, &golden_path, &golden)
            .expect_err("a Fast manifest with an Accurate golden header must be rejected");
        match error {
            FrameGoldenError::PhysicsProfileMismatch {
                golden_path: reported_path,
                header_profile,
                manifest_profile,
            } => {
                assert_eq!(reported_path, golden_path);
                assert_eq!(header_profile, PhysicsProfile::Accurate);
                assert_eq!(manifest_profile, PhysicsProfile::Fast);
            }
            other => panic!("unexpected error for {name}: {other}"),
        }
    }
}
