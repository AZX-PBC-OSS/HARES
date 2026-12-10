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

use std::cell::RefCell;
use std::path::{Path, PathBuf};

thread_local! {
    /// The per-thread overlay cache. Unlike a process static, a thread-local
    /// guard is dropped when its thread exits, so cached test overlays do not
    /// accumulate in the system temporary directory across nextest processes.
    static OVERLAY: RefCell<Option<tempfile::TempDir>> = const { RefCell::new(None) };
}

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
/// into `repo` (a copy off unix). The caller retains the returned guard for
/// as long as the overlay is in use, so its directory is removed on drop.
pub fn closed_gap_defaults(repo: &Path) -> tempfile::TempDir {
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
    dir
}

/// The cached overlay path for callers whose configuration stores only paths.
/// The guard remains in thread-local storage and is dropped with that thread.
pub fn closed_gap_defaults_path(repo: &Path) -> PathBuf {
    OVERLAY.with(|overlay| {
        let mut overlay = overlay.borrow_mut();
        overlay
            .get_or_insert_with(|| closed_gap_defaults(repo))
            .path()
            .to_path_buf()
    })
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
    fn minimal_overlay_source() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("the overlay source temp dir");
        let envelope = repo.path().join("envelope");
        std::fs::create_dir(&envelope).expect("the overlay source envelope directory");
        std::fs::write(
            envelope.join("Envelope Boundary Types.csv"),
            "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n",
        )
        .expect("the overlay source construction table");
        repo
    }

    #[test]
    fn overlay_directory_is_removed_with_its_guard() {
        let repo = minimal_overlay_source();
        let overlay = super::closed_gap_defaults(repo.path());
        let path = overlay.path().to_path_buf();
        assert!(path.exists(), "the live overlay directory exists");

        drop(overlay);

        assert!(!path.exists(), "dropping the guard removes the overlay");
    }

    #[test]
    fn cached_overlay_directory_is_removed_when_its_thread_exits() {
        let repo = minimal_overlay_source();
        let (path, existed) = std::thread::spawn(move || {
            let path = super::closed_gap_defaults_path(repo.path());
            let existed = path.exists();
            (path, existed)
        })
        .join()
        .expect("the overlay-caching thread finishes");

        assert!(existed, "the overlay exists while its thread owns it");
        assert!(!path.exists(), "thread exit removes the cached overlay");
    }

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
