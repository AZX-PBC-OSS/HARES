//! Assembled golden-fixture profile consistency: every committed manifest and
//! golden header loads through the production parsers and agrees on its
//! explicit physics profile before any run, digest, or frame write.

use std::path::PathBuf;

use frame_golden::capture::check_physics_profile;
use frame_golden::golden::GoldenDoc;
use frame_golden::manifest::{GoldenManifest, list_manifests};
use hares_input::PhysicsProfile;

fn committed_golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden")
}

#[test]
fn physics_profile_of_every_committed_golden_manifest_matches_its_header() {
    let golden_dir = committed_golden_dir();
    let manifests = list_manifests(&golden_dir).expect("the committed manifests list");
    assert_eq!(
        manifests.len(),
        12,
        "all twelve golden manifests are present"
    );

    for manifest_path in manifests {
        let manifest = GoldenManifest::load(&manifest_path)
            .unwrap_or_else(|err| panic!("{} loads: {err}", manifest_path.display()));
        let manifest_profile = manifest
            .physics_profile()
            .unwrap_or_else(|err| panic!("{} declares a profile: {err}", manifest_path.display()));
        assert_eq!(
            manifest_profile,
            PhysicsProfile::Accurate,
            "{} declares the explicit accurate profile",
            manifest_path.display()
        );

        let golden_path = frame_golden::capture::committed_golden_path(&manifest_path);
        let bytes = std::fs::read(&golden_path)
            .unwrap_or_else(|err| panic!("{} reads: {err}", golden_path.display()));
        let golden = GoldenDoc::from_bytes(&bytes)
            .unwrap_or_else(|err| panic!("{} parses: {err}", golden_path.display()));
        assert_eq!(
            golden.physics_profile,
            PhysicsProfile::Accurate,
            "{} header records the explicit accurate profile",
            golden_path.display()
        );
        check_physics_profile(&manifest, &golden_path, &golden)
            .unwrap_or_else(|err| panic!("{} matches its manifest: {err}", golden_path.display()));
    }
}
