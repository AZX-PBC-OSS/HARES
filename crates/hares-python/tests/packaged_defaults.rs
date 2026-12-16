//! The wheel's packaging: the defaults tree ships inside the package at
//! `hares/defaults/`, with no top-level `defaults/` entry, so a caller
//! without an explicit defaults path resolves the tree from the installed
//! package's own location. The extension ships as the interpreter-independent
//! `hares/_hares.abi3.so`, never an interpreter-specific `cpython-*` build.
//! The tests run release builds, so they are ignored by default and run
//! explicitly when the packaging or native linkage changes.

use std::path::PathBuf;
use std::process::Command;

// Both tests build in the shared Cargo target directory. Serialize them so
// one build cannot replace the extension artifact while the other inspects it.
static RELEASE_BUILD_EXCLUSIVITY: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
#[ignore = "runs a release wheel build; run with --ignored when the packaging changes"]
fn wheel_carries_defaults_inside_the_package() {
    let _release_build = RELEASE_BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = repo_root();
    let out_dir = tempfile::tempdir().expect("create temp dir");
    let status = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "maturin",
            "build",
            "--release",
            "--locked",
        ])
        .arg("--out")
        .arg(out_dir.path())
        .env("CARGO_BUILD_JOBS", "2")
        .current_dir(&root)
        .status()
        .expect("spawn maturin build");
    assert!(status.success(), "the wheel build succeeded");

    let mut wheels: Vec<PathBuf> = std::fs::read_dir(out_dir.path())
        .expect("read the output directory")
        .filter_map(|entry| {
            let path = entry.expect("entry").path();
            (path.extension().is_some_and(|ext| ext == "whl")).then_some(path)
        })
        .collect();
    assert_eq!(wheels.len(), 1, "exactly one wheel built");
    let wheel = wheels.pop().expect("one wheel");

    let file_name = wheel
        .file_name()
        .expect("the wheel has a file name")
        .to_string_lossy()
        .into_owned();
    assert!(
        file_name.contains("-cp312-abi3-"),
        "the wheel is a cp312 abi3 build, got {file_name}"
    );

    // The wheel's file list, read by the environment's Python: the zip
    // listing needs no third-party crate on the Rust side.
    let python = root.join(".venv/bin/python");
    let script = "import json, sys, zipfile; wheel = zipfile.ZipFile(sys.argv[1]); \
                  print(json.dumps(wheel.namelist()))";
    let output = Command::new(&python)
        .arg("-c")
        .arg(script)
        .arg(&wheel)
        .output()
        .expect("spawn python zip listing");
    assert!(output.status.success(), "the zip listing succeeded");
    let names: Vec<String> = serde_json::from_slice(&output.stdout).expect("a JSON name list");

    assert!(
        names.iter().any(|name| name == "hares/_hares.abi3.so"),
        "the wheel carries the Limited-API extension hares/_hares.abi3.so"
    );
    let cpython_extensions: Vec<&String> = names
        .iter()
        .filter(|name| name.starts_with("hares/_hares.cpython-") && name.ends_with(".so"))
        .collect();
    assert!(
        cpython_extensions.is_empty(),
        "the wheel carries no interpreter-specific extension, got: {:?}",
        cpython_extensions
    );

    let defaults_root = root.join("python/hares/defaults");
    let shipped = collect_files(&defaults_root);
    assert!(!shipped.is_empty(), "the packaged tree carries files");
    let expected: Vec<String> = shipped
        .iter()
        .map(|path| {
            format!(
                "hares/defaults/{}",
                path.strip_prefix(&defaults_root)
                    .expect("under the tree")
                    .to_string_lossy()
            )
        })
        .collect();
    let top_level_defaults: Vec<&String> = names
        .iter()
        .filter(|name| name.split('/').next() == Some("defaults"))
        .collect();
    assert!(
        top_level_defaults.is_empty(),
        "no top-level defaults/ entry, got: {:?}",
        &top_level_defaults[..top_level_defaults.len().min(5)]
    );
    for file in &expected {
        assert!(
            names.iter().any(|name| name == file),
            "the wheel carries {file} under hares/defaults/"
        );
    }
}

/// A non-synthetic interpreter config carries the host library directory that
/// maturin's abi3 wheel config omits. The extension must still leave that
/// directory out of its native linkage when Cargo drives the build directly.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "runs a release extension build; run with --ignored when native linkage changes"]
fn extension_build_with_interpreter_config_omits_libpython_and_rpath() {
    let _release_build = RELEASE_BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = repo_root();
    let status = Command::new("cargo")
        .args([
            "build",
            "-p",
            "hares-python",
            "--release",
            "--locked",
            "--lib",
        ])
        .env("PYO3_BUILD_EXTENSION_MODULE", "1")
        .env_remove("PYO3_CONFIG_FILE")
        .env("CARGO_BUILD_JOBS", "2")
        .current_dir(&root)
        .status()
        .expect("spawn extension build");
    assert!(status.success(), "the extension build succeeded");

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        })
        .unwrap_or_else(|| root.join("target"));
    let extension = target_dir.join("release/lib_hares.so");
    let output = Command::new("readelf")
        .arg("-d")
        .arg(&extension)
        .output()
        .expect("spawn readelf");
    assert!(output.status.success(), "readelf inspected the extension");
    let dynamic = String::from_utf8(output.stdout).expect("readelf output is UTF-8");

    let libpython: Vec<&str> = dynamic
        .lines()
        .filter(|line| line.contains("(NEEDED)") && line.contains("libpython"))
        .collect();
    assert!(
        libpython.is_empty(),
        "the extension does not link the host libpython, got: {libpython:?}"
    );
    assert!(
        !dynamic.contains("(RPATH)") && !dynamic.contains("(RUNPATH)"),
        "the extension records no host Python rpath:\n{dynamic}"
    );
}

fn collect_files(dir: &PathBuf) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read the tree") {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.is_dir() {
            files.extend(collect_files(&path));
        } else {
            files.push(path);
        }
    }
    files.sort();
    files
}
