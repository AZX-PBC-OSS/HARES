use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const REQUIRED_FILES: [&str; 4] = [
    "building.xml",
    "schedule.csv",
    "reference_output.parquet",
    "config.toml",
];

#[derive(Debug, Clone)]
pub struct ParityFixture {
    pub id: String,
    pub building_xml: PathBuf,
    pub schedule_csv: PathBuf,
    /// The fixture's hourly weather source: a case-local `weather.epw`
    /// override when present, else the shared canonical Denver file.
    pub hourly_weather_epw: PathBuf,
    /// The case's simulation step in seconds, from `[simulation] time_res`.
    /// The harness generates the case's OCHRE-held weather at this step from
    /// `hourly_weather_epw`.
    pub time_res_s: u32,
    pub reference_output_parquet: PathBuf,
    pub config_toml: PathBuf,
}

#[derive(Debug, Clone)]
pub struct IncompleteFixture {
    pub id: String,
    pub root: PathBuf,
    pub missing_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum DiscoveredFixture {
    Complete(ParityFixture),
    Incomplete(IncompleteFixture),
}

pub fn parity_fixture_root() -> PathBuf {
    if let Some(explicit_root) = std::env::var_os("HARES_PARITY_FIXTURE_ROOT") {
        return PathBuf::from(explicit_root);
    }

    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/parity")
}

pub fn discover_fixtures() -> io::Result<Vec<DiscoveredFixture>> {
    let root = parity_fixture_root();
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut fixtures = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let entry_path = entry.path();
        if !entry_path.is_dir() {
            continue;
        }

        let fixture_id = entry.file_name().to_string_lossy().trim().to_string();
        if fixture_id.is_empty() {
            continue;
        }

        let mut missing_files = Vec::new();
        for required in REQUIRED_FILES {
            if !entry_path.join(required).exists() {
                missing_files.push(required.to_string());
            }
        }

        // The case's step, from its config: the held weather file's interval
        // must equal it so the environment resample is a no-op. The held file
        // is generated on demand at this step, never read from a committed
        // copy.
        let config_path = entry_path.join("config.toml");
        let mut time_res_s = 0u32;
        if config_path.exists() {
            let config_contents = fs::read_to_string(&config_path)?;
            let config: toml::Table = toml::from_str(&config_contents)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let time_res: i64 = config
                .get("simulation")
                .and_then(|sim| sim.get("time_res"))
                .and_then(|v| v.as_integer())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("fixture {fixture_id}: no [simulation] time_res"),
                    )
                })?;
            time_res_s = u32::try_from(time_res).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "fixture {fixture_id}: [simulation] time_res must be a positive whole number of seconds, got {time_res}"
                    ),
                )
            })?;
        }

        if missing_files.is_empty() {
            fixtures.push(DiscoveredFixture::Complete(ParityFixture {
                id: fixture_id,
                building_xml: entry_path.join("building.xml"),
                schedule_csv: entry_path.join("schedule.csv"),
                hourly_weather_epw: super::ochre_hold::parity_hourly_epw(&entry_path)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
                time_res_s,
                reference_output_parquet: entry_path.join("reference_output.parquet"),
                config_toml: entry_path.join("config.toml"),
            }));
        } else {
            fixtures.push(DiscoveredFixture::Incomplete(IncompleteFixture {
                id: fixture_id,
                root: entry_path,
                missing_files,
            }));
        }
    }

    fixtures.sort_by_key(|fixture| match fixture {
        DiscoveredFixture::Complete(complete) => complete.id.clone(),
        DiscoveredFixture::Incomplete(incomplete) => incomplete.id.clone(),
    });

    Ok(fixtures)
}

/// Fail closed when the corpus discovery yields nothing to validate: an
/// empty complete set is a broken corpus or a wrong fixture root, and a
/// quiet pass there would green-light every later assertion for free.
/// Non-corpus directories beside real fixtures (a smoke case, a cache
/// directory) are ordinary incomplete entries and do not trip this.
pub fn ensure_non_empty_corpus(
    complete: &[ParityFixture],
    incomplete: &[IncompleteFixture],
    root: &Path,
) -> Result<(), String> {
    if complete.is_empty() {
        return Err(format!(
            "no complete parity fixtures found under {}: \
             {} incomplete entr{} present; set HARES_PARITY_FIXTURE_ROOT \
             or populate the corpus",
            root.display(),
            incomplete.len(),
            if incomplete.len() == 1 { "y" } else { "ies" },
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hermetic_root() -> PathBuf {
        PathBuf::from("/hermetic/parity-corpus")
    }

    #[test]
    fn empty_corpus_is_rejected_naming_root_and_incomplete_count() {
        let incomplete = IncompleteFixture {
            id: "smoke".to_string(),
            root: hermetic_root().join("smoke"),
            missing_files: vec!["building.xml".to_string()],
        };
        let err = ensure_non_empty_corpus(&[], &[incomplete], &hermetic_root())
            .expect_err("an empty complete corpus must fail");
        assert!(
            err.contains(hermetic_root().to_string_lossy().as_ref()),
            "the error names the fixture root: {err}"
        );
        assert!(
            err.contains("1 incomplete entry"),
            "the error names the incomplete count: {err}"
        );
    }

    #[test]
    fn fixture_weather_defaults_to_the_shared_canonical_source() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            crate::ochre_hold::parity_hourly_epw(dir.path()).expect("default resolves"),
            crate::ochre_hold::denver_hourly_epw()
        );
    }

    #[test]
    fn fixture_weather_override_takes_precedence_over_the_shared_source() {
        let dir = tempfile::tempdir().expect("temp dir");
        let override_epw = dir.path().join("weather.epw");
        std::fs::write(&override_epw, "case-local weather").expect("override writes");
        assert_eq!(
            crate::ochre_hold::parity_hourly_epw(dir.path()).expect("override resolves"),
            override_epw
        );
    }

    #[test]
    fn fixture_weather_directory_override_fails_closed_naming_the_fixture() {
        let dir = tempfile::tempdir().expect("temp dir");
        let fixture = dir.path().join("broken_fixture");
        std::fs::create_dir_all(fixture.join("weather.epw")).expect("directory override");
        let err = crate::ochre_hold::parity_hourly_epw(&fixture)
            .expect_err("a directory weather override must fail closed");
        let message = err.to_string();
        assert!(message.contains("broken_fixture"), "{message}");
        assert!(message.contains("weather.epw"), "{message}");
        assert!(message.contains("not a regular file"), "{message}");
        assert!(message.contains("directory"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn fixture_weather_dangling_symlink_fails_closed_naming_the_fixture() {
        let dir = tempfile::tempdir().expect("temp dir");
        let fixture = dir.path().join("broken_fixture");
        std::fs::create_dir_all(&fixture).expect("fixture directory");
        std::os::unix::fs::symlink(fixture.join("missing.epw"), fixture.join("weather.epw"))
            .expect("dangling symlink");
        let err = crate::ochre_hold::parity_hourly_epw(&fixture)
            .expect_err("a dangling weather override must fail closed");
        let message = err.to_string();
        assert!(message.contains("broken_fixture"), "{message}");
        assert!(message.contains("weather.epw"), "{message}");
        assert!(message.contains("not a regular file"), "{message}");
        assert!(message.contains("dangling symbolic link"), "{message}");
    }

    #[test]
    fn complete_fixtures_pass_the_guard_despite_incomplete_entries() {
        let complete = ParityFixture {
            id: "real".to_string(),
            building_xml: hermetic_root().join("real/building.xml"),
            schedule_csv: hermetic_root().join("real/schedule.csv"),
            hourly_weather_epw: super::super::ochre_hold::denver_hourly_epw(),
            time_res_s: 900,
            reference_output_parquet: hermetic_root().join("real/reference_output.parquet"),
            config_toml: hermetic_root().join("real/config.toml"),
        };
        let incomplete = IncompleteFixture {
            id: "__pycache__".to_string(),
            root: hermetic_root().join("__pycache__"),
            missing_files: REQUIRED_FILES.map(String::from).to_vec(),
        };
        ensure_non_empty_corpus(&[complete], &[incomplete], &hermetic_root())
            .expect("a non-empty complete corpus with incomplete entries passes");
    }
}
