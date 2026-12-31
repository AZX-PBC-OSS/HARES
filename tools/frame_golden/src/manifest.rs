//! Golden fixture manifests: `tests/fixtures/golden/<name>.toml`.
//!
//! The manifest names the exact feature set the fixture runs under, the
//! defaults directory, optional per-file defaults replacements, a
//! `SimulationConfig` table verbatim, an optional `[tariff]` table
//! (dwelling manifests only), and the homes; a fleet manifest also states
//! each home's weight and its `[fleet]` table (the fleet report's request:
//! the selection, the frequency and the health policy). Dwelling and fleet
//! manifests declare `physics_profile` inside `[simulation]`; a
//! `resstock_fleet` manifest declares it top-level and carries no
//! `[simulation]` table.
//! Unknown keys are rejected at every level the tool owns, so a typo
//! cannot silently change what a golden pins.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::FixedOffset;
use serde::Deserialize;

use crate::error::{FrameGoldenError, FrameGoldenResult};

/// The simulation features a fixture runs under. `dst` is a no-op engine
/// selector retained for compatibility: the engine honours daylight saving
/// unconditionally, so it no longer changes behaviour, but the manifests
/// that were captured under it still name it. A new behaviour-changing
/// feature extends this enum, which rejects any other spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Feature {
    Dst,
}

impl Feature {
    pub fn as_str(self) -> &'static str {
        match self {
            Feature::Dst => "dst",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestKind {
    Dwelling,
    Fleet,
    #[serde(rename = "resstock_fleet")]
    ResstockFleet,
}

/// The `[fleet]` table's variable selection, as the manifest spells it:
/// `verbosity-N` selects every variable the home's catalogue declares at
/// verbosity level N or below. Any other spelling is rejected at parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestSelection {
    Verbosity(u8),
}

impl ManifestSelection {
    /// The verbosity level the selection stands for.
    pub fn verbosity(self) -> u8 {
        match self {
            ManifestSelection::Verbosity(level) => level,
        }
    }
}

impl<'de> Deserialize<'de> for ManifestSelection {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        let level = text
            .strip_prefix("verbosity-")
            .and_then(|rest| rest.parse::<u8>().ok())
            .ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "unknown selection {text:?}: the accepted spelling is \"verbosity-<level>\" with a level of 0 to {}",
                    hares_input::MAX_VERBOSITY
                ))
            })?;
        if level > hares_input::MAX_VERBOSITY {
            return Err(serde::de::Error::custom(format!(
                "selection {text:?}: verbosity level {level} exceeds the maximum of {}",
                hares_input::MAX_VERBOSITY
            )));
        }
        Ok(ManifestSelection::Verbosity(level))
    }
}

/// The manifest's `[fleet]` table's alignment, as the manifest spells it:
/// a fixed UTC offset (`"+00:00"`, `"-07:00"`) is the engine's
/// `Alignment::Instant`, the offset the homes reduce and label on; the
/// spelling `"local_clock"` is the engine's `Alignment::LocalClock`. Any
/// other spelling is rejected at parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestAlignment {
    Instant(FixedOffset),
    LocalClock,
}

impl ManifestAlignment {
    /// The engine's alignment the spelling states.
    #[must_use]
    pub fn alignment(self) -> hares_fleet::Alignment {
        match self {
            ManifestAlignment::Instant(offset) => hares_fleet::Alignment::Instant(offset),
            ManifestAlignment::LocalClock => hares_fleet::Alignment::LocalClock,
        }
    }
}

impl<'de> Deserialize<'de> for ManifestAlignment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        if text.eq_ignore_ascii_case("local_clock") {
            return Ok(ManifestAlignment::LocalClock);
        }
        text.parse::<FixedOffset>()
            .map(ManifestAlignment::Instant)
            .map_err(|err| {
                serde::de::Error::custom(format!(
                    "unknown alignment {text:?}: the accepted spellings are a fixed UTC \
                 offset (for example \"+00:00\" or \"-07:00\") or \"local_clock\": {err}"
                ))
            })
    }
}

/// The manifest's required `[fleet]` table for the fleet kinds: the fleet
/// report's request, as the engine spells it. The frequency is a
/// `hares_input::Frequency` verbatim (`"hourly"`, `{ minutes = 15 }`, and so
/// on); the selection is the `verbosity-N` spelling; the optional
/// `health_policy` is a `hares_input::HealthPolicy` verbatim, the default
/// empty policy left implicit; the optional `alignment` is the fleet's
/// declared time alignment, absent meaning no declared alignment (the
/// engine's own meaning).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetReportSpec {
    /// The frequency the fleet's products are bucketed at.
    pub frequency: hares_input::Frequency,
    /// The variable selection the fleet's homes report.
    pub selection: ManifestSelection,
    /// The fleet's health policy, applied to every home's run.
    #[serde(default)]
    pub health_policy: Option<hares_input::HealthPolicy>,
    /// The fleet's declared time alignment; absent means no declared
    /// alignment.
    #[serde(default)]
    pub alignment: Option<ManifestAlignment>,
}

impl FleetReportSpec {
    /// The engine's fleet report the table states.
    #[must_use]
    pub fn fleet_report(&self) -> hares_fleet::FleetReport {
        hares_fleet::FleetReport {
            selection: hares_input::Selection::Verbosity(self.selection.verbosity()),
            frequency: self.frequency,
            health_policy: self.health_policy.clone().unwrap_or_default(),
        }
    }
}

/// One `[[home]]` entry. Paths are repository-relative; `overrides` is the
/// engine's equipment override map verbatim.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeEntry {
    pub bldg_id: i64,
    pub hpxml: String,
    pub schedule: String,
    pub weather: String,
    /// The home's sample weight: what the home contributes to the fleet
    /// aggregate. Required for kind "fleet" and rejected for kind
    /// "dwelling"; a NaN, infinite or negative value fails the run when
    /// `Fleet::with_sample_weights` classifies it.
    pub weight: Option<f64>,
    pub overrides: serde_json::Value,
}

/// The manifest's optional `[tariff]` table: the tariff a dwelling run is
/// billed under and the IANA zone its billing periods resolve in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TariffConfig {
    /// Repository-relative JSON file deserialized into
    /// `hares_tariff::ElectricTariff` and checked with `validate()`.
    pub file: String,
    /// IANA zone name (for example `America/Denver`).
    pub zone: String,
}

impl TariffConfig {
    /// The zone as a `chrono_tz::Tz`, with the zone name in the error.
    fn zone_tz(&self) -> Result<chrono_tz::Tz, String> {
        self.zone
            .parse::<chrono_tz::Tz>()
            .map_err(|err| format!("zone {:?}: {err}", self.zone))
    }
}

/// A golden fixture manifest, parsed with unknown keys rejected.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoldenManifest {
    pub kind: ManifestKind,
    pub features: Vec<Feature>,
    pub defaults: String,
    #[serde(default)]
    pub defaults_files: BTreeMap<String, String>,
    /// A `SimulationConfig` table verbatim, required for kinds "dwelling"
    /// and "fleet" and rejected for kind "resstock_fleet" (whose homes'
    /// sim config is the ResStock constructor's own).
    #[serde(default)]
    pub simulation: Option<toml::Table>,
    /// Defaulted so a manifest with no `[[home]]` reaches the domain
    /// validator (which states the per-kind rule) instead of a generic
    /// serde missing-field error.
    #[serde(default)]
    pub home: Vec<HomeEntry>,
    /// The optional `[tariff]` table. `parse` checks its shape (dwelling
    /// manifests only, `file` and `zone` present, no other key) and parses
    /// `zone`; [`GoldenManifest::tariff`] reads and validates the file at
    /// run time.
    #[serde(default)]
    pub tariff: Option<TariffConfig>,
    /// Kind "resstock_fleet" only: the metadata parquet the fleet builds
    /// from, repository-relative. Every other kind rejects the key.
    #[serde(default)]
    pub metadata: Option<String>,
    /// Kind "resstock_fleet" only: the unpacked buildings directory
    /// (`bldg<bldg_id:07>/home.xml` and `in.schedules.csv` per building),
    /// repository-relative.
    #[serde(default)]
    pub buildings_dir: Option<String>,
    /// Kind "resstock_fleet" only: the weather directory the buildings'
    /// HPXML station FIPS resolve against, repository-relative.
    #[serde(default)]
    pub weather_dir: Option<String>,
    /// Kind "resstock_fleet" only: the ResStock release the metadata
    /// speaks.
    #[serde(default, deserialize_with = "resstock_version")]
    pub version: Option<hares_input::ResStockVersion>,
    /// Kind "resstock_fleet" only: the simulation duration in seconds.
    /// The fleet's own sim config (the ResStock constructor's) carries the
    /// start, the step and the output settings.
    #[serde(default)]
    pub duration: Option<u64>,
    /// Kind "resstock_fleet" only: the physics profile passed to the
    /// ResStock constructor. Kind "dwelling" and "fleet" carry their
    /// profile in `[simulation]` and reject this top-level key; the
    /// optional field exists so the manifest validator can state that
    /// rule instead of a generic serde unknown-field error.
    #[serde(default)]
    pub physics_profile: Option<hares_input::PhysicsProfile>,
    /// The required `[fleet]` table for the fleet kinds (`fleet` and
    /// `resstock_fleet`): the fleet report's request. Kind "dwelling"
    /// rejects the table.
    #[serde(default)]
    pub fleet: Option<FleetReportSpec>,
    /// Where the manifest was parsed from, for error messages; not part
    /// of the manifest text itself.
    #[serde(skip)]
    pub source: PathBuf,
}

/// Deserializes a `ResStockVersion` from its release spelling, so a
/// manifest naming an unknown release fails with the known spellings.
fn resstock_version<'de, D>(
    deserializer: D,
) -> Result<Option<hares_input::ResStockVersion>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = Option::<String>::deserialize(deserializer)?;
    match text {
        None => Ok(None),
        Some(text) => text.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Reads `[simulation].physics_profile` from the raw table, rejecting both
/// an absent key and an invalid token. A serde default on
/// `SimulationConfig` would otherwise mask an omitted key as `accurate`.
fn simulation_physics_profile(
    simulation: &toml::Table,
) -> Result<hares_input::PhysicsProfile, String> {
    let value = simulation.get("physics_profile").ok_or_else(|| {
        "[simulation] requires physics_profile: dwelling and fleet manifests must state \"accurate\" or \"fast\" explicitly"
            .to_string()
    })?;
    let token = value.as_str().ok_or_else(|| {
        "[simulation].physics_profile must be a string token: \"accurate\" or \"fast\"".to_string()
    })?;
    token
        .parse::<hares_input::PhysicsProfile>()
        .map_err(|err| format!("[simulation].physics_profile: {err}"))
}

/// Every field of `hares_input::SimulationConfig`. A manifest key outside this
/// list is rejected instead of being silently dropped by serde defaults.
const SIMULATION_KEYS: &[&str] = &[
    "start_time",
    "duration",
    "time_res",
    "reports",
    "diagnostics",
    "metrics",
    "output_chunk_size",
    "max_memory_rows",
    "setpoint_deadband_c",
    "metrics_min_hvac_runtime_fraction",
    "metrics_min_hvac_delivered_j",
    "master_seed",
    "scenario_seed",
    "schedule_diversity",
    "civil_timezone",
    "daylight_saving",
    "site_location",
    "max_consecutive_step_failures",
    "health_policy",
    "first_hour_interpolation",
    "weather_year",
    "warmup",
    "grid",
    "strict_envelope_lut",
    "physics_profile",
];

/// The feature set the running binary was built with. The tool's features
/// forward to `hares-core`, so this is also the engine's feature set. `dst`
/// is a no-op engine selector: it still selects the fixtures captured under
/// it, so the manifest selection keeps its exact-match contract.
pub fn running_features() -> Vec<String> {
    if cfg!(feature = "dst") {
        vec!["dst".to_string()]
    } else {
        Vec::new()
    }
}

impl GoldenManifest {
    /// Parses a manifest from bytes with unknown keys rejected everywhere.
    pub fn parse(path: &Path, text: &str) -> FrameGoldenResult<Self> {
        let mut manifest: Self =
            toml::from_str(text).map_err(|err| FrameGoldenError::Manifest {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;
        manifest.source = path.to_path_buf();
        manifest.validate(path)?;
        Ok(manifest)
    }

    /// Loads and validates a manifest from disk. A manifest with a
    /// `[tariff]` table also has its tariff file read, parsed and
    /// validated here, so a bad tariff fails when the manifest loads.
    pub fn load(path: &Path) -> FrameGoldenResult<Self> {
        let text = std::fs::read_to_string(path)?;
        let manifest = Self::parse(path, &text)?;
        manifest.tariff(&repo_root(path))?;
        Ok(manifest)
    }

    fn validate(&self, path: &Path) -> FrameGoldenResult<()> {
        let fail = |detail: String| FrameGoldenError::Manifest {
            path: path.to_path_buf(),
            detail,
        };
        match self.kind {
            ManifestKind::ResstockFleet => {
                if self.physics_profile.is_none() {
                    return Err(fail(
                        "kind \"resstock_fleet\" requires the key \"physics_profile\"".to_string(),
                    ));
                }
            }
            ManifestKind::Dwelling | ManifestKind::Fleet => {
                if self.physics_profile.is_some() {
                    return Err(fail(format!(
                        "top-level physics_profile is accepted for kind \"resstock_fleet\" only, found kind {:?}: state physics_profile in [simulation]",
                        self.kind
                    )));
                }
            }
        }
        let resstock_only_keys: [(&str, bool); 5] = [
            ("metadata", self.metadata.is_some()),
            ("buildings_dir", self.buildings_dir.is_some()),
            ("weather_dir", self.weather_dir.is_some()),
            ("version", self.version.is_some()),
            ("duration", self.duration.is_some()),
        ];
        match self.kind {
            ManifestKind::ResstockFleet => {
                for (key, present) in resstock_only_keys {
                    if !present {
                        return Err(fail(format!(
                            "kind \"resstock_fleet\" requires the key {key:?}"
                        )));
                    }
                }
                if !self.home.is_empty() {
                    return Err(fail(
                        "kind \"resstock_fleet\" takes no [[home]] entries: the homes come from the metadata"
                            .to_string(),
                    ));
                }
                if self.duration == Some(0) {
                    return Err(fail("duration must be positive".to_string()));
                }
            }
            ManifestKind::Dwelling | ManifestKind::Fleet => {
                for (key, present) in resstock_only_keys {
                    if present {
                        return Err(fail(format!(
                            "{key} is accepted for kind \"resstock_fleet\" only, found kind {:?}",
                            self.kind
                        )));
                    }
                }
            }
        }
        // The [fleet] table: required for both fleet kinds, rejected for
        // kind "dwelling".
        match (self.kind, self.fleet.is_some()) {
            (ManifestKind::Dwelling, true) => {
                return Err(fail(format!(
                    "fleet is accepted for the fleet kinds only, found kind {:?}",
                    self.kind
                )));
            }
            (ManifestKind::Fleet, false) => {
                return Err(fail(
                    "kind \"fleet\" requires the [fleet] table: the fleet report's \
                     selection, frequency and health policy"
                        .to_string(),
                ));
            }
            (ManifestKind::ResstockFleet, false) => {
                return Err(fail(
                    "kind \"resstock_fleet\" requires the [fleet] table: the fleet \
                     report's selection, frequency and health policy"
                        .to_string(),
                ));
            }
            (ManifestKind::Dwelling | ManifestKind::Fleet | ManifestKind::ResstockFleet, _) => {}
        }
        match &self.simulation {
            Some(simulation) => {
                if self.kind == ManifestKind::ResstockFleet {
                    return Err(fail(format!(
                        "[simulation] is accepted for kinds \"dwelling\" and \"fleet\" only, found kind {:?}: a resstock fleet's sim config is its constructor's own",
                        self.kind
                    )));
                }
                for key in simulation.keys() {
                    if !SIMULATION_KEYS.contains(&key.as_str()) {
                        return Err(fail(format!(
                            "unknown key {key:?} in [simulation]: known keys are {SIMULATION_KEYS:?}"
                        )));
                    }
                }
                if let Err(detail) = simulation_physics_profile(simulation) {
                    return Err(fail(detail));
                }
            }
            None if self.kind != ManifestKind::ResstockFleet => {
                return Err(fail(format!(
                    "kind {:?} requires a [simulation] table",
                    self.kind
                )));
            }
            None => {}
        }
        if let Some(tariff) = &self.tariff {
            if self.kind != ManifestKind::Dwelling {
                return Err(fail(format!(
                    "[tariff] is accepted for kind \"dwelling\" only, found kind {:?}",
                    self.kind
                )));
            }
            tariff
                .zone_tz()
                .map_err(|detail| fail(format!("[tariff] {detail}")))?;
        }
        let count = self.home.len();
        match self.kind {
            ManifestKind::Dwelling if count != 1 => Err(fail(format!(
                "kind \"dwelling\" requires exactly one [[home]], found {count}"
            ))),
            ManifestKind::Fleet if count < 2 => Err(fail(format!(
                "kind \"fleet\" requires two or more [[home]] entries, found {count}"
            ))),
            ManifestKind::Dwelling | ManifestKind::Fleet | ManifestKind::ResstockFleet => Ok(()),
        }?;
        for home in &self.home {
            match (self.kind, home.weight) {
                (ManifestKind::Fleet, None) => {
                    return Err(fail(format!(
                        "[[home]] bldg_id {}: weight is required for kind \"fleet\"",
                        home.bldg_id
                    )));
                }
                (ManifestKind::Dwelling, Some(_)) => {
                    return Err(fail(format!(
                        "[[home]] bldg_id {}: weight is accepted for kind \"fleet\" only, found kind {:?}",
                        home.bldg_id, self.kind
                    )));
                }
                // A resstock fleet takes no [[home]] entries at all; the
                // check above rejects one before the weights matter.
                (ManifestKind::ResstockFleet, _weight) => {}
                (ManifestKind::Fleet, Some(_)) | (ManifestKind::Dwelling, None) => {}
            }
        }
        Ok(())
    }

    /// The manifest's feature set as strings, in manifest order.
    pub fn feature_names(&self) -> Vec<String> {
        self.features
            .iter()
            .map(|feature| feature.as_str().to_string())
            .collect()
    }

    /// True when the manifest's feature set equals the running binary's.
    pub fn matches_running_features(&self) -> bool {
        self.feature_names() == running_features()
    }

    /// The manifest's validated `PhysicsProfile`, with no default: a
    /// dwelling or fleet manifest reads its explicit raw
    /// `[simulation].physics_profile` key, and a resstock fleet its
    /// required top-level field. A manifest that bypassed validation and
    /// omitted the key still fails here rather than silently defaulting.
    pub fn physics_profile(&self) -> FrameGoldenResult<hares_input::PhysicsProfile> {
        let fail = |detail: String| FrameGoldenError::Manifest {
            path: self.source.clone(),
            detail,
        };
        match self.kind {
            ManifestKind::ResstockFleet => self.physics_profile.ok_or_else(|| {
                fail("kind \"resstock_fleet\" requires the key \"physics_profile\"".to_string())
            }),
            ManifestKind::Dwelling | ManifestKind::Fleet => {
                let simulation = self.simulation.as_ref().ok_or_else(|| {
                    fail(format!(
                        "kind {:?} requires a [simulation] table",
                        self.kind
                    ))
                })?;
                simulation_physics_profile(simulation).map_err(fail)
            }
        }
    }

    /// Parses the `[simulation]` table through `SimulationConfig::from_toml`
    /// so its validation rules (positive, time_res-divisible duration and
    /// the verbosity cap) apply exactly as they do anywhere else. The
    /// validator rejects a kind without the table it needs, so the
    /// `None` here is unreachable through [`GoldenManifest::load`].
    pub fn simulation_config(&self) -> FrameGoldenResult<hares_input::SimulationConfig> {
        let text = toml::to_string(self.simulation.as_ref().ok_or_else(|| {
            FrameGoldenError::SimulationConfig(format!(
                "manifest {:?}: kind {:?} carries no [simulation] table",
                self.source, self.kind
            ))
        })?)
        .map_err(|err| FrameGoldenError::SimulationConfig(err.to_string()))?;
        hares_input::SimulationConfig::from_toml(&text)
            .map_err(|err| FrameGoldenError::SimulationConfig(err.to_string()))
    }

    /// Reads, parses and validates the manifest's tariff file against the
    /// repository root: `file` is resolved with `repo_path`, deserialized
    /// strictly into `hares_tariff::ElectricTariff` (unknown keys included,
    /// so a misspelled key fails here) and checked with `validate()`.
    /// Returns the tariff with its zone, or `None` when the manifest
    /// carries no `[tariff]` table. Every failure names the manifest, the
    /// `[tariff]` field and the cause.
    pub fn tariff(
        &self,
        root: &Path,
    ) -> FrameGoldenResult<Option<(hares_tariff::ElectricTariff, chrono_tz::Tz)>> {
        let Some(config) = &self.tariff else {
            return Ok(None);
        };
        let manifest_path = self.source.clone();
        let fail = |detail: String| FrameGoldenError::Manifest {
            path: manifest_path.clone(),
            detail,
        };

        let file_path = repo_path(root, &config.file);
        let text = std::fs::read_to_string(&file_path).map_err(|err| {
            fail(format!(
                "[tariff] file {:?}: cannot be read: {err}",
                config.file
            ))
        })?;
        let tariff: hares_tariff::ElectricTariff = serde_json::from_str(&text)
            .map_err(|err| fail(format!("[tariff] file {:?}: {err}", config.file)))?;
        tariff.validate().map_err(|err| {
            fail(format!(
                "[tariff] file {:?}: validate() failed: {err}",
                config.file
            ))
        })?;
        let tz = config
            .zone_tz()
            .map_err(|detail| fail(format!("[tariff] {detail}")))?;
        Ok(Some((tariff, tz)))
    }
}

/// Finds the repository root: the nearest ancestor of the manifest that
/// holds a `.git` entry, falling back to the workspace root baked in at
/// compile time (the crate sits at `tools/frame_golden`, two levels below
/// the root) so a manifest outside the repository (the smoke manifest)
/// still resolves repository-relative paths.
pub fn repo_root(manifest_path: &Path) -> PathBuf {
    let mut dir = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    loop {
        if dir.join(".git").exists() {
            return dir;
        }
        if !dir.pop() {
            break;
        }
    }
    compile_time_repo_root()
}

fn compile_time_repo_root() -> PathBuf {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    crate_dir
        .parent()
        .and_then(|tools| tools.parent())
        .map(Path::to_path_buf)
        .expect("crate dir sits two levels below the repository root")
}

/// Resolves a repository-relative path against the repository root.
pub fn repo_path(root: &Path, relative: &str) -> PathBuf {
    root.join(relative)
}

/// Resolves a `<name>` (or explicit manifest path) to a manifest file: an
/// existing file is used as is, anything else names a fixture under
/// `tests/fixtures/golden/`.
pub fn resolve_manifest(root: &Path, name: &str) -> PathBuf {
    let as_path = PathBuf::from(name);
    if as_path.is_file() {
        return as_path;
    }
    root.join("tests")
        .join("fixtures")
        .join("golden")
        .join(format!("{name}.toml"))
}

/// Lists the manifest files in a directory of fixtures.
pub fn list_manifests(dir: &Path) -> FrameGoldenResult<Vec<PathBuf>> {
    let mut manifests = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            manifests.push(path);
        }
    }
    manifests.sort();
    Ok(manifests)
}

/// Selects the manifests whose feature set equals `features` exactly.
pub fn select_manifests(dir: &Path, features: &[String]) -> FrameGoldenResult<Vec<PathBuf>> {
    let mut selected = Vec::new();
    for path in list_manifests(dir)? {
        let manifest = GoldenManifest::load(&path)?;
        if manifest.feature_names() == *features {
            selected.push(path);
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pin: `SIMULATION_KEYS` is exactly `SimulationConfig`'s field
    /// names. A struct field the list omits makes a manifest that sets it
    /// rejected as an unknown key (the list went stale, as
    /// `max_consecutive_step_failures` did); a list entry the struct lacks
    /// lets a manifest through that the engine's own deserialisation then
    /// refuses. Every `Option` field is populated with `Some(...)` so
    /// `to_toml()` serialises every field and cannot silently omit a missing
    /// allowlist entry.
    #[test]
    fn simulation_keys_match_the_struct() {
        let cfg = hares_input::SimulationConfig {
            daylight_saving: hares_input::DaylightSavingMode::default(),
            max_memory_rows: Some(100_000),
            start_time: chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
                .expect("parse start"),
            duration: chrono::Duration::seconds(86400),
            time_res: chrono::Duration::seconds(3600),
            reports: vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Memory,
            }],
            diagnostics: false,
            metrics: false,
            output_chunk_size: 1024,
            setpoint_deadband_c: Some(1.0),
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            master_seed: 0,
            scenario_seed: Some(3),
            schedule_diversity: Default::default(),
            civil_timezone: Some("UTC".into()),
            site_location: hares_input::SiteLocationOverride {
                latitude_deg: Some(40.0),
                longitude_deg: None,
                elevation_m: None,
                utc_offset_h: None,
            },
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::default(),
            grid: Default::default(),
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::Accurate,
        };
        let text = cfg.to_toml().expect("serialise the config");
        let table: toml::Table = toml::from_str(&text).expect("parse the TOML back");

        for key in table.keys() {
            assert!(
                SIMULATION_KEYS.contains(&key.as_str()),
                "SIMULATION_KEYS omits the struct field {key:?}; a manifest that \
                 sets it in [simulation] is rejected as an unknown key"
            );
        }
        for key in SIMULATION_KEYS {
            assert!(
                table.contains_key(*key),
                "SIMULATION_KEYS entry {key:?} is no SimulationConfig field; the \
                 manifest would accept a key the engine then refuses"
            );
        }
    }

    #[test]
    fn manifest_parses_configured_simulation_fields() {
        let toml_text = r#"
kind = "dwelling"
features = []
defaults = "python/hares/defaults"

[simulation]
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 3600
max_memory_rows = 100000
metrics_min_hvac_runtime_fraction = 0.25
metrics_min_hvac_delivered_j = 7200000.0
physics_profile = "accurate"

[[home]]
bldg_id = 1
hpxml = "tests/fixtures/hpxml/ochre_samples/base.xml"
schedule = "tests/fixtures/resstock/2025.1/bldg0176227/in.schedules.csv"
weather = "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"
overrides = {}
"#;
        let manifest = GoldenManifest::parse(Path::new("test_simulation_fields.toml"), toml_text)
            .expect("manifest with configured simulation fields should parse");
        let config = manifest
            .simulation_config()
            .expect("simulation config should parse");
        assert_eq!(config.max_memory_rows, Some(100_000));
        assert_eq!(config.metrics_min_hvac_runtime_fraction, 0.25);
        assert_eq!(config.metrics_min_hvac_delivered_j, 7_200_000.0);
    }
}
