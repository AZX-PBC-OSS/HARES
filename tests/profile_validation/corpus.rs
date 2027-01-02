//! Corpus A/B/C discovery, frozen-manifest validation, and SHA-256
//! fingerprinting.
//!
//! The committed `tests/fixtures/profile-validation/corpus-manifest.json` is
//! the single source of truth for the frozen Corpus B NZERTF inputs
//! (including the four pinned NIST measured CSVs) and Corpus C ResStock
//! 2025.1 Tier 1B; the manifest also records the deterministic Tier 2
//! premise cohort for the performance harness. Discovery fails closed with
//! every missing path named: a quiet skip or substituted fixture is never a
//! valid corpus.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::envelope::{
    CorpusFingerprints, ETNA_PENDING_STATUS, EtnaDispositionRecord, PROFILE_CONTRACT_VERSION,
};

pub const MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_REL_PATH: &str = "tests/fixtures/profile-validation/corpus-manifest.json";
pub const CORPUS_C_HOME_COUNT: usize = 42;
pub const CORPUS_C_TIER2_PREMISE_COUNT: usize = 12;
pub const CORPUS_A_ACTIVE_CASE_COUNT: usize = 10;
pub const NIST_MEASURED_FILE_NAMES: [&str; 2] = ["All-Subsystems-hour.csv", "Metadata-hour.csv"];

pub(crate) fn nist_measured_key(study_year: u8, name: &str) -> String {
    format!("year{study_year}/{name}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusError(String);

impl CorpusError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CorpusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CorpusError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRef {
    pub root: String,
    pub path: String,
    pub sha256: String,
}

impl FileRef {
    fn resolve(&self, roots: &CorpusRoots) -> Result<PathBuf, CorpusError> {
        let base = match self.root.as_str() {
            "repo" => &roots.repo_root,
            "calibration" => &roots.calibration_root,
            "cache" => &roots.cache_root,
            other => {
                return Err(CorpusError::new(format!(
                    "unknown corpus manifest root {other:?} for path {:?}",
                    self.path
                )));
            }
        };
        let relative = Path::new(&self.path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(CorpusError::new(format!(
                "corpus manifest path {:?} must be relative without '..'",
                self.path
            )));
        }
        Ok(base.join(relative))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedFileRef {
    pub name: String,
    #[serde(flatten)]
    pub file: FileRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusAManifest {
    pub bestest_active_cases: Vec<String>,
    pub weather: FileRef,
    pub etna_disposition: EtnaDispositionRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusBManifest {
    pub years: Vec<CorpusBYearManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusBYearManifest {
    pub study_year: u8,
    pub hpxml: FileRef,
    pub schedule: FileRef,
    pub weather: FileRef,
    pub measured_baseline_files: Vec<NamedFileRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusCManifest {
    pub resstock_version: String,
    pub tier1b: Tier1BManifest,
    pub tier2: Tier2Manifest,
    pub homes: BTreeMap<String, CorpusCHomeManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1BManifest {
    pub preset: String,
    pub home_count: usize,
    pub homes: Vec<Tier1BHomeManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1BHomeManifest {
    pub bldg_id: i64,
    pub cell: String,
    pub county: String,
    pub state: String,
    pub climate: String,
    pub foundation: String,
    pub heating_type_and_fuel: String,
    pub has_pv: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2Manifest {
    pub preset: String,
    pub premise_count: usize,
    pub premises: Vec<Tier2PremiseManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2PremiseManifest {
    pub cell: String,
    pub county: String,
    pub state: String,
    pub hvac: String,
    pub truth_id: i64,
    pub sibling_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusCHomeManifest {
    pub bldg_id: i64,
    pub county: String,
    #[serde(default)]
    pub bedrooms: Option<f64>,
    pub home_xml: FileRef,
    pub schedule: FileRef,
    pub weather: FileRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusManifest {
    pub manifest_version: u32,
    pub profile_contract_version: String,
    pub corpus_a: CorpusAManifest,
    pub corpus_b: CorpusBManifest,
    pub corpus_c: CorpusCManifest,
}

impl CorpusManifest {
    pub fn parse(json: &str) -> Result<Self, CorpusError> {
        let manifest: Self = serde_json::from_str(json)
            .map_err(|err| CorpusError::new(format!("corpus manifest JSON is invalid: {err}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), CorpusError> {
        if self.manifest_version != MANIFEST_VERSION {
            return Err(CorpusError::new(format!(
                "corpus manifest_version must be {MANIFEST_VERSION}, got {}",
                self.manifest_version
            )));
        }
        if self.profile_contract_version != PROFILE_CONTRACT_VERSION {
            return Err(CorpusError::new(format!(
                "corpus manifest profile_contract_version must be {PROFILE_CONTRACT_VERSION:?}, got {:?}",
                self.profile_contract_version
            )));
        }
        let expected_cases = [
            "195", "395", "600", "600ff", "640", "650", "900", "900ff", "920", "950",
        ];
        if self.corpus_a.bestest_active_cases.len() != CORPUS_A_ACTIVE_CASE_COUNT
            || self
                .corpus_a
                .bestest_active_cases
                .iter()
                .map(String::as_str)
                .ne(expected_cases)
        {
            return Err(CorpusError::new(format!(
                "corpus manifest corpus_a.bestest_active_cases must list the ten active BESTEST cases {expected_cases:?}, got {:?}",
                self.corpus_a.bestest_active_cases
            )));
        }
        if self.corpus_a.etna_disposition.status != ETNA_PENDING_STATUS
            || self.corpus_a.etna_disposition.reason.trim().is_empty()
            || self.corpus_a.etna_disposition.owner_path.trim().is_empty()
        {
            return Err(CorpusError::new(format!(
                "corpus manifest corpus_a.etna_disposition must carry status {ETNA_PENDING_STATUS:?}, reason, and owner_path"
            )));
        }
        self.validate_corpus_b_manifest()?;
        self.validate_corpus_c_manifest()?;
        Ok(())
    }

    fn validate_corpus_b_manifest(&self) -> Result<(), CorpusError> {
        if self.corpus_b.years.len() != 2 {
            return Err(CorpusError::new(format!(
                "corpus manifest Corpus B must list Year 1 and Year 2, got {} years",
                self.corpus_b.years.len()
            )));
        }
        let mut years = Vec::new();
        for year in &self.corpus_b.years {
            years.push(year.study_year);
            if year.measured_baseline_files.len() != NIST_MEASURED_FILE_NAMES.len() {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus B Year {} must list the four pinned NIST measured files across Years 1 and 2; year entry has {}",
                    year.study_year,
                    year.measured_baseline_files.len()
                )));
            }
            let names: Vec<&str> = year
                .measured_baseline_files
                .iter()
                .map(|file| file.name.as_str())
                .collect();
            for required in NIST_MEASURED_FILE_NAMES {
                if !names.contains(&required) {
                    return Err(CorpusError::new(format!(
                        "corpus manifest Corpus B Year {} is missing measured baseline file {required}",
                        year.study_year
                    )));
                }
            }
        }
        if years != vec![1, 2] {
            return Err(CorpusError::new(format!(
                "corpus manifest Corpus B study_years must be [1, 2], got {years:?}"
            )));
        }
        Ok(())
    }

    fn validate_corpus_c_manifest(&self) -> Result<(), CorpusError> {
        if self.corpus_c.resstock_version != "2025.1" {
            return Err(CorpusError::new(format!(
                "corpus manifest Corpus C must pin ResStock version 2025.1, got {:?}",
                self.corpus_c.resstock_version
            )));
        }
        let tier1b = &self.corpus_c.tier1b;
        if tier1b.home_count != CORPUS_C_HOME_COUNT || tier1b.homes.len() != CORPUS_C_HOME_COUNT {
            return Err(CorpusError::new(format!(
                "corpus manifest Corpus C Tier 1B must contain exactly {CORPUS_C_HOME_COUNT} homes; declared count {}, listed {}",
                tier1b.home_count,
                tier1b.homes.len()
            )));
        }
        let mut seen_ids = BTreeSet::new();
        let mut previous = None;
        for home in &tier1b.homes {
            if !seen_ids.insert(home.bldg_id) {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C Tier 1B repeats bldg_id {}",
                    home.bldg_id
                )));
            }
            if let Some(previous) = previous
                && home.bldg_id <= previous
            {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C Tier 1B is not in deterministic ascending bldg_id order at {}",
                    home.bldg_id
                )));
            }
            previous = Some(home.bldg_id);
            let key = bldg_key(home.bldg_id);
            let Some(home_files) = self.corpus_c.homes.get(&key) else {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C homes is missing Tier 1B home {key}"
                )));
            };
            if home_files.bldg_id != home.bldg_id {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C home {key} carries mismatched bldg_id {}",
                    home_files.bldg_id
                )));
            }
            if let Some(bedrooms) = home_files.bedrooms
                && (!bedrooms.is_finite() || bedrooms <= 0.0)
            {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C home {key} carries invalid bedrooms {bedrooms}"
                )));
            }
        }
        let tier2 = &self.corpus_c.tier2;
        if tier2.premise_count != CORPUS_C_TIER2_PREMISE_COUNT
            || tier2.premises.len() != CORPUS_C_TIER2_PREMISE_COUNT
        {
            return Err(CorpusError::new(format!(
                "corpus manifest Corpus C Tier 2 truth cohort must contain exactly {CORPUS_C_TIER2_PREMISE_COUNT} premises; declared count {}, listed {}",
                tier2.premise_count,
                tier2.premises.len()
            )));
        }
        let mut tier2_truths = BTreeSet::new();
        for premise in &tier2.premises {
            if !tier2_truths.insert(premise.truth_id) {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C Tier 2 repeats truth_id {}",
                    premise.truth_id
                )));
            }
            for id in std::iter::once(premise.truth_id).chain(premise.sibling_ids.iter().copied()) {
                let key = bldg_key(id);
                if !self.corpus_c.homes.contains_key(&key) {
                    return Err(CorpusError::new(format!(
                        "corpus manifest Corpus C homes is missing Tier 2 home {key}"
                    )));
                }
            }
        }
        for (key, home) in &self.corpus_c.homes {
            if *key != bldg_key(home.bldg_id) {
                return Err(CorpusError::new(format!(
                    "corpus manifest Corpus C home key {key} does not match bldg_id {}",
                    home.bldg_id
                )));
            }
        }
        Ok(())
    }
}

pub fn bldg_key(bldg_id: i64) -> String {
    format!("bldg{bldg_id:07}")
}

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn manifest_path(repo_root: &Path) -> PathBuf {
    repo_root.join(MANIFEST_REL_PATH)
}

pub fn load_manifest_from(path: &Path) -> Result<CorpusManifest, CorpusError> {
    let text = fs::read_to_string(path).map_err(|err| {
        CorpusError::new(format!(
            "cannot read corpus manifest {}: {err}",
            path.display()
        ))
    })?;
    CorpusManifest::parse(&text)
}

pub fn load_manifest() -> Result<CorpusManifest, CorpusError> {
    load_manifest_from(&manifest_path(&repo_root()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusRoots {
    pub repo_root: PathBuf,
    pub calibration_root: PathBuf,
    pub cache_root: PathBuf,
}

impl CorpusRoots {
    pub fn from_env() -> Result<Self, CorpusError> {
        Self::resolve(
            std::env::var_os("HARES_CALIBRATION_SYSTEM"),
            std::env::var_os("HARES_CACHE_DIR"),
            std::env::var_os("HOME"),
        )
    }

    fn resolve(
        calibration: Option<OsString>,
        cache: Option<OsString>,
        home: Option<OsString>,
    ) -> Result<Self, CorpusError> {
        let calibration_root = calibration.map(PathBuf::from).ok_or_else(|| {
            CorpusError::new(
                "cannot resolve the calibration root: set HARES_CALIBRATION_SYSTEM to the sibling HARES_CALIBRATION_SYSTEM checkout",
            )
        })?;
        let cache_root = if let Some(explicit) = cache {
            PathBuf::from(explicit)
        } else if let Some(home) = home {
            PathBuf::from(home).join(".cache/hares")
        } else {
            return Err(CorpusError::new(
                "cannot resolve the HARES cache root: set HARES_CACHE_DIR or HOME",
            ));
        };
        Ok(Self {
            repo_root: repo_root(),
            calibration_root,
            cache_root,
        })
    }
}

pub fn sha256_file(path: &Path) -> Result<String, CorpusError> {
    let mut file = File::open(path)
        .map_err(|err| CorpusError::new(format!("cannot open {}: {err}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| CorpusError::new(format!("cannot read {}: {err}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

fn fingerprint_from_hashes(entries: &[(String, String)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    for (label, hash) in sorted {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(hash.as_bytes());
        hasher.update(b"\n");
    }
    hex_lower(&hasher.finalize())
}

fn verify_file_refs(
    refs: &[(&str, &FileRef)],
    roots: &CorpusRoots,
) -> Result<BTreeMap<String, (PathBuf, String)>, CorpusError> {
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    let mut verified = BTreeMap::new();
    for (label, file_ref) in refs {
        let path = file_ref.resolve(roots)?;
        if !path.is_file() {
            missing.push(format!("{label} -> {}", path.display()));
            continue;
        }
        let actual = sha256_file(&path)?;
        if actual != file_ref.sha256 {
            mismatched.push(format!(
                "{label} -> {}: expected SHA-256 {}, got {}",
                path.display(),
                file_ref.sha256,
                actual
            ));
            continue;
        }
        verified.insert((*label).to_string(), (path, actual));
    }
    if !missing.is_empty() || !mismatched.is_empty() {
        let mut parts = Vec::new();
        if !missing.is_empty() {
            parts.push(format!(
                "missing required corpus file(s):\n  {}",
                missing.join("\n  ")
            ));
        }
        if !mismatched.is_empty() {
            parts.push(format!(
                "corpus SHA-256 mismatch(es):\n  {}",
                mismatched.join("\n  ")
            ));
        }
        return Err(CorpusError::new(parts.join("\n")));
    }
    Ok(verified)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusACase {
    pub id: String,
    pub fixture_path: PathBuf,
    pub free_float: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusA {
    pub cases: Vec<CorpusACase>,
    pub weather: PathBuf,
    pub etna_disposition: EtnaDispositionRecord,
    pub fingerprint: String,
}

pub fn is_free_float_case(case_id: &str) -> bool {
    matches!(case_id.to_ascii_lowercase().as_str(), "600ff" | "900ff")
}

pub fn discover_corpus_a(
    manifest: &CorpusManifest,
    roots: &CorpusRoots,
) -> Result<CorpusA, CorpusError> {
    manifest.validate()?;
    let weather_path = manifest.corpus_a.weather.resolve(roots)?;
    let verified_weather =
        verify_file_refs(&[("corpus_a/weather", &manifest.corpus_a.weather)], roots)?;
    let mut entries = Vec::with_capacity(CORPUS_A_ACTIVE_CASE_COUNT + 1);
    entries.push((
        "corpus_a/weather".to_string(),
        verified_weather
            .get("corpus_a/weather")
            .expect("weather verified")
            .1
            .clone(),
    ));
    let mut cases = Vec::with_capacity(manifest.corpus_a.bestest_active_cases.len());
    let mut missing = Vec::new();
    for id in &manifest.corpus_a.bestest_active_cases {
        let fixture_path = roots
            .repo_root
            .join(format!("tests/fixtures/bestest/{id}.toml"));
        if !fixture_path.is_file() {
            missing.push(format!("BESTEST case {id} -> {}", fixture_path.display()));
            continue;
        }
        let hash = sha256_file(&fixture_path)?;
        entries.push((format!("corpus_a/bestest/{id}.toml"), hash));
        cases.push(CorpusACase {
            id: id.clone(),
            fixture_path,
            free_float: is_free_float_case(id),
        });
    }
    if !missing.is_empty() {
        return Err(CorpusError::new(format!(
            "missing required Corpus A fixture(s):\n  {}",
            missing.join("\n  ")
        )));
    }
    Ok(CorpusA {
        cases,
        weather: weather_path,
        etna_disposition: manifest.corpus_a.etna_disposition.clone(),
        fingerprint: fingerprint_from_hashes(&entries),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusBYear {
    pub study_year: u8,
    pub hpxml: PathBuf,
    pub schedule: PathBuf,
    pub weather: PathBuf,
    pub measured_baseline_files: BTreeMap<String, PathBuf>,
    pub measured_baseline_hashes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusB {
    pub years: Vec<CorpusBYear>,
    pub nist_measured_hashes: BTreeMap<String, String>,
    pub fingerprint: String,
}

fn corpus_b_refs(manifest: &CorpusManifest) -> Vec<(String, FileRef)> {
    let mut refs = Vec::new();
    for year in &manifest.corpus_b.years {
        let prefix = format!("corpus_b/year{}", year.study_year);
        refs.push((format!("{prefix}/hpxml"), year.hpxml.clone()));
        refs.push((format!("{prefix}/schedule"), year.schedule.clone()));
        refs.push((format!("{prefix}/weather"), year.weather.clone()));
        for measured in &year.measured_baseline_files {
            refs.push((
                format!("{prefix}/nist/{}", measured.name),
                measured.file.clone(),
            ));
        }
    }
    refs
}

pub fn discover_corpus_b(
    manifest: &CorpusManifest,
    roots: &CorpusRoots,
) -> Result<CorpusB, CorpusError> {
    manifest.validate()?;
    let refs = corpus_b_refs(manifest);
    let ref_slices: Vec<(&str, &FileRef)> = refs
        .iter()
        .map(|(label, file_ref)| (label.as_str(), file_ref))
        .collect();
    let verified = verify_file_refs(&ref_slices, roots)?;
    let mut entries = Vec::with_capacity(verified.len());
    for (label, (_, hash)) in &verified {
        entries.push((label.clone(), hash.clone()));
    }
    let mut years = Vec::with_capacity(manifest.corpus_b.years.len());
    let mut nist_measured_hashes = BTreeMap::new();
    for year in &manifest.corpus_b.years {
        let prefix = format!("corpus_b/year{}", year.study_year);
        let path_of = |suffix: &str| {
            verified
                .get(&format!("{prefix}/{suffix}"))
                .unwrap_or_else(|| panic!("{prefix}/{suffix} was verified"))
                .0
                .clone()
        };
        let mut measured_files = BTreeMap::new();
        let mut measured_hashes = BTreeMap::new();
        for measured in &year.measured_baseline_files {
            let label = format!("{prefix}/nist/{}", measured.name);
            let (path, hash) = verified
                .get(&label)
                .unwrap_or_else(|| panic!("{label} was verified"));
            measured_files.insert(measured.name.clone(), path.clone());
            measured_hashes.insert(measured.name.clone(), hash.clone());
            nist_measured_hashes.insert(
                nist_measured_key(year.study_year, &measured.name),
                hash.clone(),
            );
        }
        years.push(CorpusBYear {
            study_year: year.study_year,
            hpxml: path_of("hpxml"),
            schedule: path_of("schedule"),
            weather: path_of("weather"),
            measured_baseline_files: measured_files,
            measured_baseline_hashes: measured_hashes,
        });
    }
    Ok(CorpusB {
        years,
        nist_measured_hashes,
        fingerprint: fingerprint_from_hashes(&entries),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusCHome {
    pub bldg_id: i64,
    pub county: String,
    pub bedrooms: Option<f64>,
    pub cell: Option<String>,
    pub state: Option<String>,
    pub climate: Option<String>,
    pub foundation: Option<String>,
    pub heating_type_and_fuel: Option<String>,
    pub has_pv: Option<bool>,
    pub hpxml: PathBuf,
    pub schedule: PathBuf,
    pub weather: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusCTier2Premise {
    pub cell: String,
    pub county: String,
    pub state: String,
    pub hvac: String,
    pub truth_id: i64,
    pub sibling_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusC {
    pub resstock_version: String,
    pub homes: Vec<CorpusCHome>,
    pub tier2: Vec<CorpusCTier2Premise>,
    pub fingerprint: String,
}

pub fn discover_corpus_c(
    manifest: &CorpusManifest,
    roots: &CorpusRoots,
) -> Result<CorpusC, CorpusError> {
    manifest.validate()?;
    if manifest.corpus_c.tier1b.homes.len() != CORPUS_C_HOME_COUNT {
        return Err(CorpusError::new(format!(
            "Corpus C Tier 1B must contain exactly {CORPUS_C_HOME_COUNT} homes, found {}",
            manifest.corpus_c.tier1b.homes.len()
        )));
    }
    let mut refs: Vec<(String, FileRef)> = Vec::new();
    for (key, home) in &manifest.corpus_c.homes {
        refs.push((
            format!("corpus_c/homes/{key}/home_xml"),
            home.home_xml.clone(),
        ));
        refs.push((
            format!("corpus_c/homes/{key}/schedule"),
            home.schedule.clone(),
        ));
        refs.push((
            format!("corpus_c/homes/{key}/weather"),
            home.weather.clone(),
        ));
    }
    let ref_slices: Vec<(&str, &FileRef)> = refs
        .iter()
        .map(|(label, file_ref)| (label.as_str(), file_ref))
        .collect();
    let verified = verify_file_refs(&ref_slices, roots)?;

    let tier1_meta: BTreeMap<i64, &Tier1BHomeManifest> = manifest
        .corpus_c
        .tier1b
        .homes
        .iter()
        .map(|home| (home.bldg_id, home))
        .collect();
    let mut homes = Vec::with_capacity(manifest.corpus_c.homes.len());
    let mut tier1_entries = Vec::with_capacity(CORPUS_C_HOME_COUNT);
    for (key, home_manifest) in &manifest.corpus_c.homes {
        let path = |suffix: &str| {
            verified
                .get(&format!("corpus_c/homes/{key}/{suffix}"))
                .unwrap_or_else(|| panic!("{key}/{suffix} was verified"))
                .0
                .clone()
        };
        let meta = tier1_meta.get(&home_manifest.bldg_id).copied();
        homes.push(CorpusCHome {
            bldg_id: home_manifest.bldg_id,
            county: home_manifest.county.clone(),
            bedrooms: home_manifest.bedrooms,
            cell: meta.map(|meta| meta.cell.clone()),
            state: meta.map(|meta| meta.state.clone()),
            climate: meta.map(|meta| meta.climate.clone()),
            foundation: meta.map(|meta| meta.foundation.clone()),
            heating_type_and_fuel: meta.map(|meta| meta.heating_type_and_fuel.clone()),
            has_pv: meta.map(|meta| meta.has_pv),
            hpxml: path("home_xml"),
            schedule: path("schedule"),
            weather: path("weather"),
        });
        if meta.is_some() {
            for suffix in ["home_xml", "schedule", "weather"] {
                let label = format!("corpus_c/homes/{key}/{suffix}");
                let hash = verified
                    .get(&label)
                    .unwrap_or_else(|| panic!("{label} was verified"))
                    .1
                    .clone();
                tier1_entries.push((format!("corpus_c/tier1b/{key}/{suffix}"), hash));
            }
            // The annual runner applies this manifest value as an HPXML data
            // patch, so it is simulation input just like the referenced files.
            let bedrooms = serde_json::to_string(&home_manifest.bedrooms)
                .expect("validated bedroom counts serialize");
            tier1_entries.push((format!("corpus_c/tier1b/{key}/bedrooms_override"), bedrooms));
        }
    }
    let tier2 = manifest
        .corpus_c
        .tier2
        .premises
        .iter()
        .map(|premise| CorpusCTier2Premise {
            cell: premise.cell.clone(),
            county: premise.county.clone(),
            state: premise.state.clone(),
            hvac: premise.hvac.clone(),
            truth_id: premise.truth_id,
            sibling_ids: premise.sibling_ids.clone(),
        })
        .collect();
    Ok(CorpusC {
        resstock_version: manifest.corpus_c.resstock_version.clone(),
        homes,
        tier2,
        fingerprint: fingerprint_from_hashes(&tier1_entries),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredCorpora {
    pub a: CorpusA,
    pub b: CorpusB,
    pub c: CorpusC,
}

impl DiscoveredCorpora {
    pub fn discover(manifest: &CorpusManifest, roots: &CorpusRoots) -> Result<Self, CorpusError> {
        Ok(Self {
            a: discover_corpus_a(manifest, roots)?,
            b: discover_corpus_b(manifest, roots)?,
            c: discover_corpus_c(manifest, roots)?,
        })
    }

    pub fn fingerprints(&self) -> CorpusFingerprints {
        CorpusFingerprints {
            corpus_a: self.a.fingerprint.clone(),
            corpus_b: self.b.fingerprint.clone(),
            corpus_c: self.c.fingerprint.clone(),
            nist_measured: self.b.nist_measured_hashes.clone(),
        }
    }
}

fn write_temp_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create temp parent");
    }
    let mut file = File::create(path).expect("create temp file");
    file.write_all(contents).expect("write temp file");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_manifest_freezes_all_corpus_lists() {
        let manifest = load_manifest().expect("committed corpus manifest loads");
        assert_eq!(manifest.corpus_a.bestest_active_cases.len(), 10);
        assert_eq!(
            manifest.corpus_a.etna_disposition.status,
            crate::envelope::ETNA_PENDING_STATUS
        );
        assert!(
            manifest
                .corpus_a
                .etna_disposition
                .reason
                .contains("guard-zone")
        );
        assert!(manifest.corpus_a.etna_disposition.reason.contains("film"));
        assert_eq!(manifest.corpus_b.years.len(), 2);
        let mut nist_names = BTreeSet::new();
        for year in &manifest.corpus_b.years {
            assert_eq!(year.measured_baseline_files.len(), 2);
            for file in &year.measured_baseline_files {
                assert!(NIST_MEASURED_FILE_NAMES.contains(&file.name.as_str()));
                nist_names.insert((year.study_year, file.name.clone()));
            }
        }
        assert_eq!(nist_names.len(), 4);
        assert_eq!(manifest.corpus_c.tier1b.homes.len(), 42);
        assert_eq!(manifest.corpus_c.tier2.premises.len(), 12);
        assert_eq!(manifest.corpus_c.homes.len(), 62);
        let ids: Vec<i64> = manifest
            .corpus_c
            .tier1b
            .homes
            .iter()
            .map(|home| home.bldg_id)
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted, "Tier 1B home order is deterministic ascending");
    }

    #[test]
    fn committed_corpus_a_discovers_all_ten_bestest_fixtures() {
        let manifest = load_manifest().expect("manifest");
        let roots = CorpusRoots {
            repo_root: repo_root(),
            calibration_root: PathBuf::from("/nonexistent/calibration"),
            cache_root: PathBuf::from("/nonexistent/cache"),
        };
        let corpus_a = discover_corpus_a(&manifest, &roots).expect("Corpus A discovers");
        assert_eq!(corpus_a.cases.len(), 10);
        assert!(
            corpus_a
                .cases
                .iter()
                .any(|case| case.id == "600ff" && case.free_float)
        );
        assert!(
            corpus_a
                .cases
                .iter()
                .any(|case| case.id == "900ff" && case.free_float)
        );
        assert!(corpus_a.cases.iter().filter(|case| case.free_float).count() == 2);
        assert_eq!(corpus_a.fingerprint.len(), 64);
        assert!(corpus_a.weather.is_file());
        let envelope = crate::envelope::Envelope::load(
            &repo_root().join("tests/fixtures/profile-validation/fast-envelope.json"),
        )
        .expect("committed profile envelope loads");
        assert_eq!(
            corpus_a.fingerprint, envelope.corpus_fingerprints.corpus_a,
            "the committed profile envelope must fingerprint the current Corpus A fixtures"
        );
    }

    #[test]
    fn committed_corpus_b_manifest_fingerprints_match_committed_envelope() {
        let manifest = load_manifest().expect("manifest");
        let entries: Vec<(String, String)> = corpus_b_refs(&manifest)
            .into_iter()
            .map(|(label, file_ref)| (label, file_ref.sha256))
            .collect();
        let expected_fingerprint = fingerprint_from_hashes(&entries);
        let expected_nist: BTreeMap<String, String> = manifest
            .corpus_b
            .years
            .iter()
            .flat_map(|year| {
                year.measured_baseline_files.iter().map(move |file| {
                    (
                        nist_measured_key(year.study_year, &file.name),
                        file.file.sha256.clone(),
                    )
                })
            })
            .collect();
        let envelope = crate::envelope::Envelope::load(
            &repo_root().join("tests/fixtures/profile-validation/fast-envelope.json"),
        )
        .expect("committed profile envelope loads");
        assert_eq!(
            expected_fingerprint, envelope.corpus_fingerprints.corpus_b,
            "the committed profile envelope must fingerprint the current Corpus B fixtures"
        );
        assert_eq!(
            expected_nist, envelope.corpus_fingerprints.nist_measured,
            "the committed profile envelope must pin the current Corpus B NIST measured hashes"
        );
    }

    #[test]
    fn missing_corpus_b_files_fail_closed_naming_every_missing_path() {
        let manifest = load_manifest().expect("manifest");
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = CorpusRoots {
            repo_root: repo_root(),
            calibration_root: tmp.path().join("calibration"),
            cache_root: tmp.path().join("cache"),
        };
        let err = discover_corpus_b(&manifest, &roots).expect_err("missing Corpus B fails");
        let message = err.to_string();
        for year in [1, 2] {
            assert!(
                message.contains(&format!("nzertf_y{year}.xml")),
                "error names year {year} XML: {message}"
            );
            assert!(
                message.contains(&format!("nzertf_y{year}_weather_hybrid.csv")),
                "error names year {year} weather: {message}"
            );
        }
        assert!(message.contains("All-Subsystems-hour.csv"), "{message}");
        assert!(message.contains("Metadata-hour.csv"), "{message}");
    }

    #[test]
    fn missing_corpus_c_files_fail_closed_and_wrong_count_is_rejected() {
        let manifest = load_manifest().expect("manifest");
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = CorpusRoots {
            repo_root: repo_root(),
            calibration_root: tmp.path().join("calibration"),
            cache_root: tmp.path().join("cache"),
        };
        let err = discover_corpus_c(&manifest, &roots).expect_err("missing Corpus C fails");
        let message = err.to_string();
        assert!(
            message.contains("missing required corpus file(s)"),
            "{message}"
        );
        assert!(message.contains("bldg0000709/home.xml"), "{message}");

        let mut wrong_count = manifest.clone();
        wrong_count.corpus_c.tier1b.homes.pop();
        assert!(wrong_count.validate().is_err());
        let err = discover_corpus_c(&wrong_count, &roots).expect_err("count 41 must fail");
        assert!(err.to_string().contains("exactly 42 homes"), "{err}");
    }

    #[test]
    fn file_hash_mismatch_is_rejected_naming_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("data/input.txt");
        write_temp_file(&path, b"contents");
        let ref_with_bad_hash = FileRef {
            root: "cache".to_string(),
            path: "data/input.txt".to_string(),
            sha256: "0".repeat(64),
        };
        let roots = CorpusRoots {
            repo_root: tmp.path().to_path_buf(),
            calibration_root: tmp.path().to_path_buf(),
            cache_root: tmp.path().to_path_buf(),
        };
        let err = verify_file_refs(&[("input", &ref_with_bad_hash)], &roots)
            .expect_err("hash mismatch fails");
        let message = err.to_string();
        assert!(message.contains("SHA-256 mismatch"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
    }

    #[test]
    fn manifest_rejects_escaping_paths_and_unknown_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = CorpusRoots {
            repo_root: tmp.path().to_path_buf(),
            calibration_root: tmp.path().to_path_buf(),
            cache_root: tmp.path().to_path_buf(),
        };
        for (root, path) in [("cache", "../escape"), ("unknown", "file")] {
            let file_ref = FileRef {
                root: root.to_string(),
                path: path.to_string(),
                sha256: "a".repeat(64),
            };
            assert!(file_ref.resolve(&roots).is_err());
        }
    }

    #[test]
    fn corpus_c_fingerprint_covers_bedroom_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let empty = tmp.path().join("empty");
        write_temp_file(&empty, b"");
        let empty_hash = sha256_file(&empty).expect("hash empty fixture");
        let mut manifest = load_manifest().expect("manifest");
        for home in manifest.corpus_c.homes.values_mut() {
            for file in [&mut home.home_xml, &mut home.schedule, &mut home.weather] {
                file.root = "cache".to_string();
                file.path = "empty".to_string();
                file.sha256 = empty_hash.clone();
            }
        }
        let roots = CorpusRoots {
            repo_root: tmp.path().to_path_buf(),
            calibration_root: tmp.path().to_path_buf(),
            cache_root: tmp.path().to_path_buf(),
        };
        let before = discover_corpus_c(&manifest, &roots).expect("Corpus C discovers");
        manifest
            .corpus_c
            .homes
            .get_mut("bldg0000049")
            .expect("Tier 1B home")
            .bedrooms = Some(4.0);
        let after = discover_corpus_c(&manifest, &roots).expect("changed Corpus C discovers");

        assert_ne!(
            before.fingerprint, after.fingerprint,
            "the bedroom patch changes simulation input and must change the fingerprint"
        );
    }

    #[test]
    fn fingerprint_is_order_independent_and_content_sensitive() {
        let first = fingerprint_from_hashes(&[
            ("b".to_string(), "22".repeat(32)),
            ("a".to_string(), "11".repeat(32)),
        ]);
        let second = fingerprint_from_hashes(&[
            ("a".to_string(), "11".repeat(32)),
            ("b".to_string(), "22".repeat(32)),
        ]);
        assert_eq!(first, second);
        let changed = fingerprint_from_hashes(&[
            ("a".to_string(), "33".repeat(32)),
            ("b".to_string(), "22".repeat(32)),
        ]);
        assert_ne!(first, changed);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn from_env_requires_declared_roots_without_a_personal_fallback() {
        let missing = CorpusRoots::resolve(None, None, Some(OsString::from("/tmp/home")))
            .expect_err("missing HARES_CALIBRATION_SYSTEM must fail closed");
        assert!(
            missing.to_string().contains("HARES_CALIBRATION_SYSTEM"),
            "{missing}"
        );

        let missing_cache =
            CorpusRoots::resolve(Some(OsString::from("/tmp/calibration")), None, None)
                .expect_err("missing HARES_CACHE_DIR and HOME must fail closed");
        assert!(missing_cache.to_string().contains("HARES_CACHE_DIR"));
        assert!(missing_cache.to_string().contains("HOME"));

        let resolved = CorpusRoots::resolve(
            Some(OsString::from("/tmp/calibration")),
            Some(OsString::from("/tmp/cache")),
            Some(OsString::from("/tmp/home")),
        )
        .expect("declared roots resolve");
        assert_eq!(resolved.calibration_root, PathBuf::from("/tmp/calibration"));
        assert_eq!(resolved.cache_root, PathBuf::from("/tmp/cache"));

        let home_default = CorpusRoots::resolve(
            Some(OsString::from("/tmp/calibration")),
            None,
            Some(OsString::from("/tmp/home")),
        )
        .expect("HOME cache default resolves");
        assert_eq!(
            home_default.cache_root,
            PathBuf::from("/tmp/home/.cache/hares")
        );
    }
}
