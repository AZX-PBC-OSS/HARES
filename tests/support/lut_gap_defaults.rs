//! A test-only defaults overlay that closes the two envelope
//! construction-table gaps the corpus homes hit, so a home built for a
//! fleet-mechanics or regression test does not degrade on a construction
//! warning.
//!
//! The shipped table has no `Garage Roof` row whose `Construction Type` is
//! `Flat` and no `Foundation Wall` `Finished Basement` row whose
//! `Insulation Details` is `R9`. The relaxed lookup selected the nearest
//! existing row for each: the `asphalt or fiberglass shingles, Unfinished,
//! Uninsulated, Pitched, Radiant Barrier` roof row and `FB, R5`. The added
//! rows reuse those rows' `Boundary Type` and `Assembly R Value`, so the
//! material lookup and the assembled RC are identical to the fallback they
//! replaced.
//!
//! Included with `#[path]` by the fleet crate's tests and the regression
//! harness; it depends only on `std` and `tempfile`.

use std::path::{Path, PathBuf};

/// The two `Envelope Boundary Types.csv` rows that close the gaps, each
/// copying the `Boundary Type` of the row the relaxed lookup chose.
const CLOSED_GAP_BOUNDARY_ROWS: &str = concat!(
    "Garage Roof,\"asphalt or fiberglass shingles, Unfinished, Uninsulated, Pitched, Radiant Barrier\",",
    "asphalt or fiberglass shingles,Flat,\"Unfinished, Uninsulated\",",
    "Copied from the Pitched Radiant Barrier row,0.2447154061\n",
    "Foundation Wall,\"FB, R5\",,Finished Basement,R9,\"Copied from FB, R5\",1.2905439903\n",
);

/// Mirrors `repo` into a fresh temp directory, appending the two closed-gap
/// rows to its `Envelope Boundary Types.csv`; every other file is a symlink
/// into `repo` (a copy off unix). The temp directory is kept for the process,
/// so a caller resolves the overlay once.
pub fn closed_gap_defaults(repo: &Path) -> PathBuf {
    let dir = tempfile::tempdir().expect("the overlay temp dir");
    for entry in std::fs::read_dir(repo).expect("the defaults tree reads") {
        let entry = entry.expect("an entry");
        if entry.file_name() == "envelope" {
            continue;
        }
        link_or_copy(&entry.path(), &dir.path().join(entry.file_name()));
    }
    let envelope = dir.path().join("envelope");
    std::fs::create_dir(&envelope).expect("the envelope directory");
    for entry in std::fs::read_dir(repo.join("envelope")).expect("the envelope tree reads") {
        let entry = entry.expect("an entry");
        let name = entry.file_name();
        if name == "Envelope Boundary Types.csv" {
            let mut text =
                std::fs::read_to_string(entry.path()).expect("the boundary types CSV reads");
            text.push_str(CLOSED_GAP_BOUNDARY_ROWS);
            std::fs::write(envelope.join(&name), text).expect("the boundary types CSV writes");
        } else {
            link_or_copy(&entry.path(), &envelope.join(&name));
        }
    }
    dir.keep()
}

#[cfg(unix)]
fn link_or_copy(source: &Path, target: &Path) {
    std::os::unix::fs::symlink(source, target).expect("the defaults entry symlinks");
}

#[cfg(not(unix))]
fn link_or_copy(source: &Path, target: &Path) {
    copy_entry(source, target);
}

#[cfg(any(test, not(unix)))]
fn copy_entry(source: &Path, target: &Path) {
    if source.is_dir() {
        std::fs::create_dir_all(target).expect("the defaults directory creates");
        for entry in std::fs::read_dir(source).expect("the defaults directory reads") {
            let entry = entry.expect("an entry");
            copy_entry(&entry.path(), &target.join(entry.file_name()));
        }
    } else {
        std::fs::copy(source, target).expect("the defaults entry copies");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn defaults_overlay_copies_nested_directories_without_symlinks() {
        let source = tempfile::tempdir().expect("the source temp dir");
        let target = tempfile::tempdir().expect("the target temp dir");
        let nested = source.path().join("hvac/cooling");
        std::fs::create_dir_all(&nested).expect("the nested source creates");
        std::fs::write(nested.join("curve.csv"), "curve,1.0\n").expect("the source writes");

        super::copy_entry(&source.path().join("hvac"), &target.path().join("hvac"));

        assert_eq!(
            std::fs::read_to_string(target.path().join("hvac/cooling/curve.csv"))
                .expect("the nested copy reads"),
            "curve,1.0\n"
        );
    }
}
