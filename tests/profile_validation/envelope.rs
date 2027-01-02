//! Declared-envelope serde I/O and fail-closed validation.
//!
//! The envelope records the frozen-corpus SHA-256 fingerprints, profile
//! contract version, build identity, date, the pre-registered J-1 ceiling
//! verdict, the explicit Corpus A ETNA model-surface disposition, the typed
//! NZERTF measured-baseline payload, and the maximum absolute observed
//! error per metric. A later measurement may not exceed the pinned declared
//! envelope or move the corpus fingerprint; both fail closed here.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::metrics::{FixtureDiagnostics, ObservedMaxAbsError, ceilings};

pub const ENVELOPE_SCHEMA_VERSION: u32 = 1;
pub const PROFILE_CONTRACT_VERSION: &str = "hares-profile-contract-1";
pub const ETNA_PENDING_STATUS: &str = "pending_model_surface";

/// The four NIST measured files whose SHA-256 digests the corpus fingerprint
/// pins and the envelope carries.
pub const REQUIRED_NIST_MEASURED_KEYS: [&str; 4] = [
    "year1/All-Subsystems-hour.csv",
    "year1/Metadata-hour.csv",
    "year2/All-Subsystems-hour.csv",
    "year2/Metadata-hour.csv",
];

const REQUIRED_WHOLE_HOME_CHANNELS: [&str; 2] = ["net_elec", "gross_elec"];
const REQUIRED_SUB_METER_CHANNELS: [&str; 5] = ["hvac", "dhw", "base", "pv", "indoor_temp_c"];
const REQUIRED_NIST_FILES: [&str; 2] = ["All-Subsystems-hour.csv", "Metadata-hour.csv"];
const REQUIRED_PROFILES: [&str; 2] = ["accurate", "fast"];
const REQUIRED_CORPUS_AB_FIXTURES: [&str; 12] = [
    "195",
    "395",
    "600",
    "600ff",
    "640",
    "650",
    "900",
    "900ff",
    "920",
    "950",
    "nzertf_year1",
    "nzertf_year2",
];

#[derive(Debug, Clone, PartialEq)]
pub enum EnvelopeError {
    Json(String),
    Io(String),
    Invalid {
        field: String,
        reason: String,
    },
    NonFinite {
        field: String,
        value: f64,
    },
    Negative {
        field: String,
        value: f64,
    },
    FingerprintMismatch {
        field: String,
        expected: String,
        actual: String,
    },
    ExceedsPinned {
        metric: String,
        observed: f64,
        pinned: f64,
    },
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(message) => write!(f, "envelope JSON is invalid: {message}"),
            Self::Io(message) => write!(f, "envelope I/O failed: {message}"),
            Self::Invalid { field, reason } => {
                write!(f, "envelope field {field} is invalid: {reason}")
            }
            Self::NonFinite { field, value } => {
                write!(f, "envelope field {field} is non-finite: {value}")
            }
            Self::Negative { field, value } => {
                write!(f, "envelope field {field} is negative: {value}")
            }
            Self::FingerprintMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "corpus SHA-256 mismatch for {field}: expected {expected}, got {actual}"
            ),
            Self::ExceedsPinned {
                metric,
                observed,
                pinned,
            } => write!(
                f,
                "observed error for {metric} ({observed}) exceeds the pinned declared envelope ({pinned})"
            ),
        }
    }
}

impl std::error::Error for EnvelopeError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeBuildIdentity {
    pub version: String,
    pub commit: Option<String>,
    pub dirty: Option<bool>,
    pub profile: String,
    pub features: Vec<String>,
    pub rustc: String,
}

impl EnvelopeBuildIdentity {
    #[must_use]
    pub fn current() -> Self {
        let build = hares_core::BuildInfo::get();
        Self {
            version: build.version.to_string(),
            commit: build.commit.map(str::to_string),
            dirty: build.dirty,
            profile: build.profile.to_string(),
            features: build.features.iter().map(|f| (*f).to_string()).collect(),
            rustc: build.rustc.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusFingerprints {
    pub corpus_a: String,
    pub corpus_b: String,
    pub corpus_c: String,
    /// `year{N}/{file}` -> verified NIST measured CSV SHA-256.
    pub nist_measured: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtnaDispositionRecord {
    pub status: String,
    pub reason: String,
    pub owner_path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CeilingVerdict {
    pub passed: bool,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzertfMeasuredBaseline {
    pub years: Vec<NzertfMeasuredYear>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzertfMeasuredYear {
    pub study_year: u8,
    pub nist_files: BTreeMap<String, String>,
    pub profiles: BTreeMap<String, NzertfProfileBaseline>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzertfProfileBaseline {
    pub sensor_clean: NzertfMaskDiagnostics,
    pub anomaly_excluded: NzertfMaskDiagnostics,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzertfMaskDiagnostics {
    pub indoor_air_temperature_20_probe_rmse_c: f64,
    pub whole_home: BTreeMap<String, NzertfChannelDiagnostics>,
    pub sub_meters: BTreeMap<String, NzertfChannelDiagnostics>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzertfChannelDiagnostics {
    pub rmse: f64,
    pub cvrmse_15min_pct: Option<f64>,
    pub nmbe_15min_pct: Option<f64>,
    pub cvrmse_hourly_pct: Option<f64>,
    pub nmbe_hourly_pct: Option<f64>,
    pub cvrmse_daily_energy_pct: Option<f64>,
    pub nmbe_daily_energy_pct: Option<f64>,
    pub n_steps: Option<u64>,
    pub n_days: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureDiagnosticSummary {
    pub fixture_id: String,
    pub diagnostics: FixtureDiagnostics,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeDiagnostics {
    pub corpus_a_bestest: Vec<BestestBandDistance>,
    pub corpus_a_a3: A3FastDistanceSummary,
    pub corpus_ab_fixtures: Vec<FixtureDiagnosticSummary>,
    pub corpus_c: CorpusCDistributionSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BestestBandDistance {
    pub case_id: String,
    pub metric: String,
    pub accurate_value: f64,
    pub fast_value: f64,
    pub band_min: f64,
    pub band_max: f64,
    pub accurate_distance: f64,
    pub fast_distance: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A3FastDistanceSummary {
    pub single_value_within: usize,
    pub single_value_evaluated: usize,
    pub time_series_within: usize,
    pub time_series_evaluated: usize,
    pub range_cases: Vec<A3RangeDistance>,
    pub time_series: Vec<A3TimeSeriesDistance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A3RangeDistance {
    pub range_case: String,
    pub metric: String,
    pub value_kwh: f64,
    pub min_kwh: f64,
    pub max_kwh: f64,
    pub distance_kwh: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A3TimeSeriesDistance {
    pub case_id: String,
    pub date: String,
    pub pearson: f64,
    pub min_pearson: f64,
    pub rmse_kwh: f64,
    pub max_rmse_kwh: f64,
    pub inside: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusCDistributionSummary {
    pub home_count: usize,
    pub delivered_median: f64,
    pub delivered_p95: f64,
    pub site_median: f64,
    pub pooled_temp_rmse_c: f64,
    pub per_home_rmse_p95_c: f64,
    pub per_home: Vec<CorpusCHomeDiagnosticSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusCHomeDiagnosticSummary {
    pub bldg_id: i64,
    pub pooled_rmse_c: f64,
    pub delivered_ratio: f64,
    pub site_ratio: f64,
    pub site_energy_accurate_kwh: f64,
    pub site_energy_fast_kwh: f64,
    pub delivered_energy_accurate_kwh: f64,
    pub delivered_energy_fast_kwh: f64,
    pub hourly_load_mbe: [f64; 2],
    pub hourly_load_rmse_kwh: [f64; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub schema_version: u32,
    pub profile_contract_version: String,
    pub build_identity: EnvelopeBuildIdentity,
    pub date: String,
    pub corpus_fingerprints: CorpusFingerprints,
    pub corpus_a_etna_disposition: EtnaDispositionRecord,
    pub pre_registered_ceilings_verdict: CeilingVerdict,
    pub observed_max_abs_error: ObservedMaxAbsError,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nzertf_measured_baseline: Option<NzertfMeasuredBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<EnvelopeDiagnostics>,
}

fn invalid(field: &str, reason: impl Into<String>) -> EnvelopeError {
    EnvelopeError::Invalid {
        field: field.to_string(),
        reason: reason.into(),
    }
}

fn check_sha256(field: &str, value: &str) -> Result<(), EnvelopeError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(
            field,
            format!("must be a 64-character hex SHA-256, got {value:?}"),
        ));
    }
    if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(invalid(
            field,
            format!("must be lowercase hex SHA-256, got {value:?}"),
        ));
    }
    Ok(())
}

fn check_observed_value(field: &str, value: f64) -> Result<(), EnvelopeError> {
    if !value.is_finite() {
        return Err(EnvelopeError::NonFinite {
            field: field.to_string(),
            value,
        });
    }
    if value < 0.0 {
        return Err(EnvelopeError::Negative {
            field: field.to_string(),
            value,
        });
    }
    Ok(())
}

fn observed_values(observed: &ObservedMaxAbsError) -> [(&'static str, f64); 10] {
    [
        ("hourly_load_mbe_abs", observed.hourly_load_mbe_abs),
        ("hourly_zone_temp_rmse_k", observed.hourly_zone_temp_rmse_k),
        ("free_float_peak_delta_k", observed.free_float_peak_delta_k),
        ("free_float_min_delta_k", observed.free_float_min_delta_k),
        ("delivered_energy_ratio", observed.delivered_energy_ratio),
        (
            "delivered_energy_active_median",
            observed.delivered_energy_active_median,
        ),
        (
            "corpus_c_delivered_median",
            observed.corpus_c_delivered_median,
        ),
        ("corpus_c_delivered_p95", observed.corpus_c_delivered_p95),
        ("corpus_c_site_median", observed.corpus_c_site_median),
        (
            "corpus_c_pooled_temp_rmse_c",
            observed.corpus_c_pooled_temp_rmse_c,
        ),
    ]
}

fn observed_ceilings(observed: &ObservedMaxAbsError) -> [(&'static str, f64, f64); 10] {
    [
        (
            "hourly_load_mbe_abs",
            observed.hourly_load_mbe_abs,
            ceilings::HOURLY_LOAD_MBE,
        ),
        (
            "hourly_zone_temp_rmse_k",
            observed.hourly_zone_temp_rmse_k,
            ceilings::HOURLY_ZONE_TEMP_RMSE_K,
        ),
        (
            "free_float_peak_delta_k",
            observed.free_float_peak_delta_k,
            ceilings::FREE_FLOAT_PEAK_DELTA_K,
        ),
        (
            "free_float_min_delta_k",
            observed.free_float_min_delta_k,
            ceilings::FREE_FLOAT_MIN_DELTA_K,
        ),
        (
            "delivered_energy_ratio",
            observed.delivered_energy_ratio,
            ceilings::DELIVERED_ENERGY_RATIO,
        ),
        (
            "delivered_energy_active_median",
            observed.delivered_energy_active_median,
            ceilings::DELIVERED_ENERGY_ACTIVE_MEDIAN,
        ),
        (
            "corpus_c_delivered_median",
            observed.corpus_c_delivered_median,
            ceilings::CORPUS_C_DELIVERED_MEDIAN,
        ),
        (
            "corpus_c_delivered_p95",
            observed.corpus_c_delivered_p95,
            ceilings::CORPUS_C_DELIVERED_P95,
        ),
        (
            "corpus_c_site_median",
            observed.corpus_c_site_median,
            ceilings::CORPUS_C_SITE_MEDIAN,
        ),
        (
            "corpus_c_pooled_temp_rmse_c",
            observed.corpus_c_pooled_temp_rmse_c,
            ceilings::CORPUS_C_POOLED_TEMP_RMSE_C,
        ),
    ]
}

fn validate_channel_map(
    field: &str,
    channels: &BTreeMap<String, NzertfChannelDiagnostics>,
    required: &[&str],
) -> Result<(), EnvelopeError> {
    if channels.is_empty() {
        return Err(invalid(field, "must carry at least one channel diagnostic"));
    }
    for channel in required {
        if !channels.contains_key(*channel) {
            return Err(invalid(
                field,
                format!("missing required channel {channel:?}"),
            ));
        }
    }
    for (name, diagnostics) in channels {
        let base = format!("{field}.{name}");
        check_observed_value(&format!("{base}.rmse"), diagnostics.rmse)?;
        for (key, value) in [
            ("cvrmse_15min_pct", diagnostics.cvrmse_15min_pct),
            ("cvrmse_hourly_pct", diagnostics.cvrmse_hourly_pct),
            (
                "cvrmse_daily_energy_pct",
                diagnostics.cvrmse_daily_energy_pct,
            ),
        ] {
            if let Some(value) = value {
                check_observed_value(&format!("{base}.{key}"), value)?;
            }
        }
        for (key, value) in [
            ("nmbe_15min_pct", diagnostics.nmbe_15min_pct),
            ("nmbe_hourly_pct", diagnostics.nmbe_hourly_pct),
            ("nmbe_daily_energy_pct", diagnostics.nmbe_daily_energy_pct),
        ] {
            if let Some(value) = value
                && !value.is_finite()
            {
                return Err(EnvelopeError::NonFinite {
                    field: format!("{base}.{key}"),
                    value,
                });
            }
        }
        if let Some(n_steps) = diagnostics.n_steps
            && n_steps == 0
        {
            return Err(invalid(&format!("{base}.n_steps"), "must be positive"));
        }
        if let Some(n_days) = diagnostics.n_days
            && n_days == 0
        {
            return Err(invalid(&format!("{base}.n_days"), "must be positive"));
        }
    }
    Ok(())
}

fn validate_nzertf_baseline(
    baseline: &NzertfMeasuredBaseline,
    nist_measured: &BTreeMap<String, String>,
) -> Result<(), EnvelopeError> {
    if baseline.years.len() != 2 {
        return Err(invalid(
            "nzertf_measured_baseline.years",
            format!(
                "must contain Year 1 and Year 2, got {}",
                baseline.years.len()
            ),
        ));
    }
    let mut seen_years = Vec::new();
    for year in &baseline.years {
        if !(1..=2).contains(&year.study_year) || seen_years.contains(&year.study_year) {
            return Err(invalid(
                "nzertf_measured_baseline.years",
                format!("unexpected or duplicate study_year {}", year.study_year),
            ));
        }
        seen_years.push(year.study_year);
        let year_field = format!("nzertf_measured_baseline.year{}", year.study_year);
        if year.nist_files.len() != REQUIRED_NIST_FILES.len() {
            return Err(invalid(
                &format!("{year_field}.nist_files"),
                "must carry the two pinned NIST measured CSV hashes",
            ));
        }
        for file in REQUIRED_NIST_FILES {
            let Some(actual) = year.nist_files.get(file) else {
                return Err(invalid(
                    &format!("{year_field}.nist_files"),
                    format!("missing {file}"),
                ));
            };
            check_sha256(&format!("{year_field}.nist_files.{file}"), actual)?;
            let fingerprint_key = crate::corpus::nist_measured_key(year.study_year, file);
            let Some(expected) = nist_measured.get(&fingerprint_key) else {
                return Err(invalid(
                    &format!("corpus_fingerprints.nist_measured.{fingerprint_key}"),
                    "is required by the NZERTF measured baseline",
                ));
            };
            if actual != expected {
                return Err(EnvelopeError::FingerprintMismatch {
                    field: format!("{year_field}.nist_files.{file}"),
                    expected: expected.clone(),
                    actual: actual.clone(),
                });
            }
        }
        if year.profiles.len() != REQUIRED_PROFILES.len() {
            return Err(invalid(
                &format!("{year_field}.profiles"),
                "must carry both accurate and fast profiles",
            ));
        }
        for profile in REQUIRED_PROFILES {
            let Some(record) = year.profiles.get(profile) else {
                return Err(invalid(
                    &format!("{year_field}.profiles"),
                    format!("missing profile {profile}"),
                ));
            };
            for (mask_name, mask) in [
                ("sensor_clean", &record.sensor_clean),
                ("anomaly_excluded", &record.anomaly_excluded),
            ] {
                let mask_field = format!("{year_field}.{profile}.{mask_name}");
                check_observed_value(
                    &format!("{mask_field}.indoor_air_temperature_20_probe_rmse_c"),
                    mask.indoor_air_temperature_20_probe_rmse_c,
                )?;
                validate_channel_map(
                    &format!("{mask_field}.whole_home"),
                    &mask.whole_home,
                    &REQUIRED_WHOLE_HOME_CHANNELS,
                )?;
                validate_channel_map(
                    &format!("{mask_field}.sub_meters"),
                    &mask.sub_meters,
                    &REQUIRED_SUB_METER_CHANNELS,
                )?;
            }
        }
    }
    if seen_years != vec![1, 2] {
        return Err(invalid(
            "nzertf_measured_baseline.years",
            "must be ordered Year 1 then Year 2",
        ));
    }
    Ok(())
}

fn check_finite_any(field: &str, value: f64) -> Result<(), EnvelopeError> {
    if !value.is_finite() {
        return Err(EnvelopeError::NonFinite {
            field: field.to_string(),
            value,
        });
    }
    Ok(())
}

fn check_finite_nonnegative(field: &str, value: f64) -> Result<(), EnvelopeError> {
    check_finite_any(field, value)?;
    if value < 0.0 {
        return Err(EnvelopeError::Negative {
            field: field.to_string(),
            value,
        });
    }
    Ok(())
}

fn validate_diagnostics(diagnostics: &EnvelopeDiagnostics) -> Result<(), EnvelopeError> {
    if diagnostics.corpus_a_bestest.is_empty() {
        return Err(invalid(
            "diagnostics.corpus_a_bestest",
            "must carry at least one BESTEST band distance",
        ));
    }
    for (index, record) in diagnostics.corpus_a_bestest.iter().enumerate() {
        let base = format!("diagnostics.corpus_a_bestest[{index}]");
        if record.case_id.trim().is_empty() || record.metric.trim().is_empty() {
            return Err(invalid(&base, "case_id and metric must be nonempty"));
        }
        for (key, value) in [
            ("accurate_value", record.accurate_value),
            ("fast_value", record.fast_value),
            ("band_min", record.band_min),
            ("band_max", record.band_max),
            ("accurate_distance", record.accurate_distance),
            ("fast_distance", record.fast_distance),
        ] {
            check_finite_any(&format!("{base}.{key}"), value)?;
        }
        if record.band_min > record.band_max {
            return Err(invalid(&base, "band_min must not exceed band_max"));
        }
    }

    if diagnostics.corpus_ab_fixtures.is_empty() {
        return Err(invalid(
            "diagnostics.corpus_ab_fixtures",
            "must carry at least one Corpus A/B fixture diagnostics record",
        ));
    }
    let expected_fixture_ids: BTreeSet<&str> = REQUIRED_CORPUS_AB_FIXTURES.into_iter().collect();
    let actual_fixture_ids: BTreeSet<&str> = diagnostics
        .corpus_ab_fixtures
        .iter()
        .map(|fixture| fixture.fixture_id.as_str())
        .collect();
    if actual_fixture_ids != expected_fixture_ids {
        return Err(invalid(
            "diagnostics.corpus_ab_fixtures",
            "must carry exactly the 12 Corpus A/B fixture diagnostics records",
        ));
    }
    let mut fixture_ids = BTreeSet::new();
    for (index, fixture) in diagnostics.corpus_ab_fixtures.iter().enumerate() {
        let base = format!("diagnostics.corpus_ab_fixtures[{index}]");
        if fixture.fixture_id.trim().is_empty() {
            return Err(invalid(&base, "fixture_id must be nonempty"));
        }
        if !fixture_ids.insert(fixture.fixture_id.as_str()) {
            return Err(invalid(&base, "fixture_id must be unique"));
        }
        validate_fixture_diagnostics(&format!("{base}.diagnostics"), &fixture.diagnostics)?;
    }

    let a3 = &diagnostics.corpus_a_a3;
    if a3.single_value_within > a3.single_value_evaluated
        || a3.time_series_within > a3.time_series_evaluated
    {
        return Err(invalid(
            "diagnostics.corpus_a_a3",
            "within counts cannot exceed evaluated counts",
        ));
    }
    if a3.range_cases.len() != a3.single_value_evaluated {
        return Err(invalid(
            "diagnostics.corpus_a_a3.range_cases",
            "must carry one record per evaluated single-value case",
        ));
    }
    if a3.time_series.len() != a3.time_series_evaluated {
        return Err(invalid(
            "diagnostics.corpus_a_a3.time_series",
            "must carry one record per evaluated time-series case",
        ));
    }
    for (index, record) in a3.range_cases.iter().enumerate() {
        let base = format!("diagnostics.corpus_a_a3.range_cases[{index}]");
        if record.range_case.trim().is_empty() || record.metric.trim().is_empty() {
            return Err(invalid(&base, "range_case and metric must be nonempty"));
        }
        for (key, value) in [
            ("value_kwh", record.value_kwh),
            ("min_kwh", record.min_kwh),
            ("max_kwh", record.max_kwh),
            ("distance_kwh", record.distance_kwh),
        ] {
            check_finite_any(&format!("{base}.{key}"), value)?;
        }
    }
    for (index, record) in a3.time_series.iter().enumerate() {
        let base = format!("diagnostics.corpus_a_a3.time_series[{index}]");
        if record.case_id.trim().is_empty() || record.date.trim().is_empty() {
            return Err(invalid(&base, "case_id and date must be nonempty"));
        }
        for (key, value) in [
            ("pearson", record.pearson),
            ("min_pearson", record.min_pearson),
            ("rmse_kwh", record.rmse_kwh),
            ("max_rmse_kwh", record.max_rmse_kwh),
        ] {
            check_finite_any(&format!("{base}.{key}"), value)?;
        }
    }

    let corpus_c = &diagnostics.corpus_c;
    let base = "diagnostics.corpus_c";
    if corpus_c.home_count != crate::metrics::CORPUS_C_HOME_COUNT
        || corpus_c.per_home.len() != corpus_c.home_count
    {
        return Err(invalid(
            base,
            format!(
                "home_count must be exactly {} and equal per_home length",
                crate::metrics::CORPUS_C_HOME_COUNT
            ),
        ));
    }
    for (key, value) in [
        ("delivered_median", corpus_c.delivered_median),
        ("delivered_p95", corpus_c.delivered_p95),
        ("site_median", corpus_c.site_median),
        ("pooled_temp_rmse_c", corpus_c.pooled_temp_rmse_c),
        ("per_home_rmse_p95_c", corpus_c.per_home_rmse_p95_c),
    ] {
        check_finite_nonnegative(&format!("{base}.{key}"), value)?;
    }
    for (index, home) in corpus_c.per_home.iter().enumerate() {
        let base = format!("{base}.per_home[{index}]");
        for (key, value) in [
            ("pooled_rmse_c", home.pooled_rmse_c),
            ("delivered_ratio", home.delivered_ratio),
            ("site_ratio", home.site_ratio),
            ("site_energy_accurate_kwh", home.site_energy_accurate_kwh),
            ("site_energy_fast_kwh", home.site_energy_fast_kwh),
            (
                "delivered_energy_accurate_kwh",
                home.delivered_energy_accurate_kwh,
            ),
            ("delivered_energy_fast_kwh", home.delivered_energy_fast_kwh),
        ] {
            check_finite_nonnegative(&format!("{base}.{key}"), value)?;
        }
        for (index, value) in home.hourly_load_mbe.iter().enumerate() {
            check_finite_any(&format!("{base}.hourly_load_mbe[{index}]"), *value)?;
        }
        for (index, value) in home.hourly_load_rmse_kwh.iter().enumerate() {
            check_finite_nonnegative(&format!("{base}.hourly_load_rmse_kwh[{index}]"), *value)?;
        }
    }
    Ok(())
}

fn validate_fixture_diagnostics(
    base: &str,
    diagnostics: &FixtureDiagnostics,
) -> Result<(), EnvelopeError> {
    if let Some(gl14) = &diagnostics.monthly_gl14 {
        if gl14.months < 2 {
            return Err(invalid(
                &format!("{base}.monthly_gl14.months"),
                "GL14 monthly diagnostics require at least two months",
            ));
        }
        if let Some(value) = gl14.monthly_nmbe_pct {
            check_finite_any(&format!("{base}.monthly_gl14.monthly_nmbe_pct"), value)?;
        }
        if let Some(value) = gl14.monthly_cv_rmse_pct {
            check_finite_nonnegative(&format!("{base}.monthly_gl14.monthly_cv_rmse_pct"), value)?;
        }
    }
    for (profile_index, value) in diagnostics.peak_electric_power_kw.iter().enumerate() {
        if let Some(value) = *value {
            check_finite_any(
                &format!("{base}.peak_electric_power_kw[{profile_index}]"),
                value,
            )?;
        }
    }
    for (field, values) in [
        ("comfort_hours", &diagnostics.comfort_hours),
        ("unmet_load_hours", &diagnostics.unmet_load_hours),
    ] {
        for (profile_index, value) in values.iter().enumerate() {
            if let Some(value) = *value {
                check_finite_nonnegative(&format!("{base}.{field}[{profile_index}]"), value)?;
            }
        }
    }
    for (profile_index, loads) in diagnostics.component_loads_kwh.iter().enumerate() {
        let Some(loads) = loads else { continue };
        for (name, value) in loads {
            if name.trim().is_empty() {
                return Err(invalid(
                    &format!("{base}.component_loads_kwh[{profile_index}]"),
                    "component names must be nonempty",
                ));
            }
            check_finite_any(
                &format!("{base}.component_loads_kwh[{profile_index}].{name}"),
                *value,
            )?;
        }
    }
    for (field, values) in [
        ("delivered_kwh", &diagnostics.delivered_kwh),
        ("site_energy_kwh", &diagnostics.site_energy_kwh),
    ] {
        for (profile_index, value) in values.iter().enumerate() {
            check_finite_nonnegative(&format!("{base}.{field}[{profile_index}]"), *value)?;
        }
    }
    Ok(())
}

impl Envelope {
    /// Parses envelope JSON, failing closed on unknown fields or invalid
    /// syntax.
    pub fn from_json(json: &str) -> Result<Self, EnvelopeError> {
        serde_json::from_str(json).map_err(|err| EnvelopeError::Json(err.to_string()))
    }

    /// Serialises the envelope deterministically with trailing newline.
    pub fn to_json(&self) -> Result<String, EnvelopeError> {
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|err| EnvelopeError::Json(err.to_string()))?;
        json.push('\n');
        Ok(json)
    }

    pub fn load(path: &Path) -> Result<Self, EnvelopeError> {
        let text = fs::read_to_string(path)
            .map_err(|err| EnvelopeError::Io(format!("{}: {err}", path.display())))?;
        Self::from_json(&text)
    }

    pub fn save(&self, path: &Path) -> Result<(), EnvelopeError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| EnvelopeError::Io(format!("{}: {err}", parent.display())))?;
        }
        let json = self.to_json()?;
        fs::write(path, json).map_err(|err| EnvelopeError::Io(format!("{}: {err}", path.display())))
    }

    /// Saves a candidate and optionally verifies it against a pinned envelope.
    pub fn save_and_verify(
        &self,
        output_path: Option<&Path>,
        pinned_path: Option<&Path>,
    ) -> Result<(), EnvelopeError> {
        // Verify the previous declaration before writing so using one path
        // for emission and pinning cannot self-verify or overwrite a pinned
        // artifact with a candidate that regresses it.
        let pinned = pinned_path.map(Self::load).transpose()?;
        if let Some(pinned) = pinned {
            Self::verify_candidate_against_pinned(&pinned, self)?;
        }
        if let Some(path) = output_path {
            self.save(path)?;
        }
        Ok(())
    }

    pub fn merge_nzertf_measured_json(&mut self, json: &str) -> Result<(), EnvelopeError> {
        let baseline = parse_nzertf_measured_baseline(json)?;
        self.nzertf_measured_baseline = Some(baseline);
        Ok(())
    }

    /// Structural and ceiling-consistency validation, independent of an
    /// external corpus checkout.
    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if self.schema_version != ENVELOPE_SCHEMA_VERSION {
            return Err(invalid(
                "schema_version",
                format!(
                    "expected {} got {}",
                    ENVELOPE_SCHEMA_VERSION, self.schema_version
                ),
            ));
        }
        if self.profile_contract_version != PROFILE_CONTRACT_VERSION {
            return Err(invalid(
                "profile_contract_version",
                format!(
                    "expected {PROFILE_CONTRACT_VERSION:?} got {:?}",
                    self.profile_contract_version
                ),
            ));
        }
        let identity = &self.build_identity;
        for (field, value) in [
            ("build_identity.version", &identity.version),
            ("build_identity.profile", &identity.profile),
            ("build_identity.rustc", &identity.rustc),
        ] {
            if value.trim().is_empty() {
                return Err(invalid(field, "must be nonempty"));
            }
        }
        NaiveDate::parse_from_str(&self.date, "%Y-%m-%d")
            .map_err(|err| invalid("date", format!("must be YYYY-MM-DD: {err}")))?;

        check_sha256(
            "corpus_fingerprints.corpus_a",
            &self.corpus_fingerprints.corpus_a,
        )?;
        check_sha256(
            "corpus_fingerprints.corpus_b",
            &self.corpus_fingerprints.corpus_b,
        )?;
        check_sha256(
            "corpus_fingerprints.corpus_c",
            &self.corpus_fingerprints.corpus_c,
        )?;
        if self.corpus_fingerprints.nist_measured.len() != REQUIRED_NIST_MEASURED_KEYS.len() {
            return Err(invalid(
                "corpus_fingerprints.nist_measured",
                "must carry exactly the four NIST measured CSV hashes",
            ));
        }
        for key in REQUIRED_NIST_MEASURED_KEYS {
            let Some(value) = self.corpus_fingerprints.nist_measured.get(key) else {
                return Err(invalid(
                    "corpus_fingerprints.nist_measured",
                    format!("missing {key}"),
                ));
            };
            check_sha256(&format!("corpus_fingerprints.nist_measured.{key}"), value)?;
        }

        let etna = &self.corpus_a_etna_disposition;
        if etna.status != ETNA_PENDING_STATUS {
            return Err(invalid(
                "corpus_a_etna_disposition.status",
                format!("expected {ETNA_PENDING_STATUS:?} got {:?}", etna.status),
            ));
        }
        if etna.reason.trim().is_empty() || etna.owner_path.trim().is_empty() {
            return Err(invalid(
                "corpus_a_etna_disposition",
                "reason and owner_path must be nonempty",
            ));
        }

        for (field, value) in observed_values(&self.observed_max_abs_error) {
            check_observed_value(&format!("observed_max_abs_error.{field}"), value)?;
        }

        let exceeded: Vec<String> = observed_ceilings(&self.observed_max_abs_error)
            .into_iter()
            .filter(|(_, value, ceiling)| *value > *ceiling)
            .map(|(metric, value, ceiling)| {
                format!("{metric} {value} exceeds pre-registered ceiling {ceiling}")
            })
            .collect();
        let verdict = &self.pre_registered_ceilings_verdict;
        if verdict.passed != verdict.failures.is_empty() {
            return Err(invalid(
                "pre_registered_ceilings_verdict",
                "passed must equal failures.is_empty()",
            ));
        }
        if verdict.passed && !exceeded.is_empty() {
            return Err(invalid(
                "pre_registered_ceilings_verdict.passed",
                format!("claims pass but observed errors exceed ceilings: {exceeded:?}"),
            ));
        }

        if let Some(baseline) = &self.nzertf_measured_baseline {
            validate_nzertf_baseline(baseline, &self.corpus_fingerprints.nist_measured)?;
        }
        if let Some(diagnostics) = &self.diagnostics {
            validate_diagnostics(diagnostics)?;
        }
        Ok(())
    }

    /// Validates and requires the complete NZERTF measured-baseline section
    /// expected of the committed envelope.
    pub fn validate_committed(&self) -> Result<(), EnvelopeError> {
        self.validate()?;
        if self.nzertf_measured_baseline.is_none() {
            return Err(invalid(
                "nzertf_measured_baseline",
                "the committed envelope must carry the NZERTF measured baseline",
            ));
        }
        if self.diagnostics.is_none() {
            return Err(invalid(
                "diagnostics",
                "the committed envelope must carry the per-corpus diagnostics summary",
            ));
        }
        Ok(())
    }

    /// Rejects a changed corpus fingerprint.
    pub fn validate_against_corpus(
        &self,
        expected: &CorpusFingerprints,
    ) -> Result<(), EnvelopeError> {
        for (field, actual, expected) in [
            (
                "corpus_fingerprints.corpus_a",
                &self.corpus_fingerprints.corpus_a,
                &expected.corpus_a,
            ),
            (
                "corpus_fingerprints.corpus_b",
                &self.corpus_fingerprints.corpus_b,
                &expected.corpus_b,
            ),
            (
                "corpus_fingerprints.corpus_c",
                &self.corpus_fingerprints.corpus_c,
                &expected.corpus_c,
            ),
        ] {
            if actual != expected {
                return Err(EnvelopeError::FingerprintMismatch {
                    field: field.to_string(),
                    expected: expected.clone(),
                    actual: actual.clone(),
                });
            }
        }
        for key in REQUIRED_NIST_MEASURED_KEYS {
            let expected_hash = expected.nist_measured.get(key).ok_or_else(|| {
                invalid(
                    &format!("corpus_fingerprints.nist_measured.{key}"),
                    "expected corpus fingerprint is missing the NIST file hash",
                )
            })?;
            let actual_hash = self
                .corpus_fingerprints
                .nist_measured
                .get(key)
                .ok_or_else(|| {
                    invalid(
                        &format!("corpus_fingerprints.nist_measured.{key}"),
                        "envelope is missing the NIST file hash",
                    )
                })?;
            if actual_hash != expected_hash {
                return Err(EnvelopeError::FingerprintMismatch {
                    field: format!("corpus_fingerprints.nist_measured.{key}"),
                    expected: expected_hash.clone(),
                    actual: actual_hash.clone(),
                });
            }
        }
        Ok(())
    }

    /// Rejects a candidate measurement that moves the corpus fingerprint or
    /// exceeds the pinned declared envelope's observed error for any metric.
    pub fn verify_candidate_against_pinned(
        pinned: &Self,
        candidate: &Self,
    ) -> Result<(), EnvelopeError> {
        pinned.validate()?;
        candidate.validate()?;
        if pinned.nzertf_measured_baseline.is_some() && candidate.nzertf_measured_baseline.is_none()
        {
            return Err(invalid(
                "nzertf_measured_baseline",
                "a candidate verified against a committed envelope must retain the measured baseline",
            ));
        }
        if pinned.diagnostics.is_some() && candidate.diagnostics.is_none() {
            return Err(invalid(
                "diagnostics",
                "a candidate verified against a committed envelope must retain the per-corpus diagnostics",
            ));
        }
        candidate.validate_against_corpus(&pinned.corpus_fingerprints)?;
        let pinned_values: BTreeMap<&str, f64> = observed_values(&pinned.observed_max_abs_error)
            .into_iter()
            .collect();
        for (metric, observed) in observed_values(&candidate.observed_max_abs_error) {
            let pinned_value = pinned_values.get(metric).copied().ok_or_else(|| {
                invalid(
                    &format!("observed_max_abs_error.{metric}"),
                    "pinned envelope has no such metric",
                )
            })?;
            if observed > pinned_value {
                return Err(EnvelopeError::ExceedsPinned {
                    metric: metric.to_string(),
                    observed,
                    pinned: pinned_value,
                });
            }
        }
        Ok(())
    }

    /// Builds an envelope from measured corpus results.
    pub fn from_measured(
        fingerprints: CorpusFingerprints,
        etna_disposition: EtnaDispositionRecord,
        observed_max_abs_error: ObservedMaxAbsError,
        mut failures: Vec<String>,
        nzertf_measured_baseline: Option<NzertfMeasuredBaseline>,
        diagnostics: Option<EnvelopeDiagnostics>,
    ) -> Result<Self, EnvelopeError> {
        for (metric, value, ceiling) in observed_ceilings(&observed_max_abs_error) {
            if value > ceiling {
                let failure = format!("{metric} {value} exceeds pre-registered ceiling {ceiling}");
                if !failures.contains(&failure) {
                    failures.push(failure);
                }
            }
        }
        let envelope = Self {
            schema_version: ENVELOPE_SCHEMA_VERSION,
            profile_contract_version: PROFILE_CONTRACT_VERSION.to_string(),
            build_identity: EnvelopeBuildIdentity::current(),
            date: chrono::Utc::now().format("%Y-%m-%d").to_string(),
            corpus_fingerprints: fingerprints,
            corpus_a_etna_disposition: etna_disposition,
            pre_registered_ceilings_verdict: CeilingVerdict {
                passed: failures.is_empty(),
                failures,
            },
            observed_max_abs_error,
            nzertf_measured_baseline,
            diagnostics,
        };
        envelope.validate()?;
        Ok(envelope)
    }
}

pub fn parse_nzertf_measured_baseline(json: &str) -> Result<NzertfMeasuredBaseline, EnvelopeError> {
    let baseline: NzertfMeasuredBaseline =
        serde_json::from_str(json).map_err(|err| EnvelopeError::Json(err.to_string()))?;
    if baseline.years.len() != 2 {
        return Err(invalid(
            "nzertf_measured_baseline.years",
            "must contain Year 1 and Year 2",
        ));
    }
    Ok(baseline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    fn nist_hashes() -> BTreeMap<String, String> {
        REQUIRED_NIST_MEASURED_KEYS
            .into_iter()
            .map(|key| (key.to_string(), hash('a')))
            .collect()
    }

    fn channel() -> NzertfChannelDiagnostics {
        NzertfChannelDiagnostics {
            rmse: 0.25,
            cvrmse_15min_pct: Some(5.0),
            nmbe_15min_pct: Some(-1.0),
            cvrmse_hourly_pct: Some(3.0),
            nmbe_hourly_pct: Some(-0.5),
            cvrmse_daily_energy_pct: Some(2.0),
            nmbe_daily_energy_pct: Some(0.1),
            n_steps: Some(8_760),
            n_days: Some(365),
        }
    }

    fn mask() -> NzertfMaskDiagnostics {
        NzertfMaskDiagnostics {
            indoor_air_temperature_20_probe_rmse_c: 0.4,
            whole_home: REQUIRED_WHOLE_HOME_CHANNELS
                .into_iter()
                .map(|name| (name.to_string(), channel()))
                .collect(),
            sub_meters: REQUIRED_SUB_METER_CHANNELS
                .into_iter()
                .map(|name| (name.to_string(), channel()))
                .collect(),
        }
    }

    fn baseline() -> NzertfMeasuredBaseline {
        let profile = NzertfProfileBaseline {
            sensor_clean: mask(),
            anomaly_excluded: mask(),
        };
        NzertfMeasuredBaseline {
            years: [1u8, 2]
                .into_iter()
                .map(|year| NzertfMeasuredYear {
                    study_year: year,
                    nist_files: REQUIRED_NIST_FILES
                        .into_iter()
                        .map(|name| (name.to_string(), hash('a')))
                        .collect(),
                    profiles: REQUIRED_PROFILES
                        .into_iter()
                        .map(|name| (name.to_string(), profile.clone()))
                        .collect(),
                })
                .collect(),
        }
    }

    fn diagnostics() -> EnvelopeDiagnostics {
        let per_home = (0..crate::metrics::CORPUS_C_HOME_COUNT)
            .map(|index| CorpusCHomeDiagnosticSummary {
                bldg_id: index as i64,
                pooled_rmse_c: 0.4,
                delivered_ratio: 0.04,
                site_ratio: 0.02,
                site_energy_accurate_kwh: 10000.0,
                site_energy_fast_kwh: 10200.0,
                delivered_energy_accurate_kwh: 4000.0,
                delivered_energy_fast_kwh: 4200.0,
                hourly_load_mbe: [0.01, -0.02],
                hourly_load_rmse_kwh: [0.03, 0.04],
            })
            .collect();
        EnvelopeDiagnostics {
            corpus_a_bestest: vec![BestestBandDistance {
                case_id: "600".to_string(),
                metric: "annual_heating_energy_kwh".to_string(),
                accurate_value: 4434.0,
                fast_value: 4400.0,
                band_min: 3993.0,
                band_max: 4504.0,
                accurate_distance: 0.0,
                fast_distance: 0.0,
            }],
            corpus_ab_fixtures: REQUIRED_CORPUS_AB_FIXTURES
                .into_iter()
                .map(|fixture_id| FixtureDiagnosticSummary {
                    fixture_id: fixture_id.to_string(),
                    diagnostics: FixtureDiagnostics {
                        monthly_gl14: Some(crate::metrics::Gl14Diagnostics {
                            months: 12,
                            monthly_nmbe_pct: Some(1.5),
                            monthly_cv_rmse_pct: Some(2.5),
                        }),
                        peak_electric_power_kw: [None, None],
                        comfort_hours: [Some(10.0), Some(12.0)],
                        unmet_load_hours: [Some(0.0), Some(0.0)],
                        component_loads_kwh: [None, None],
                        delivered_kwh: [100.0, 101.0],
                        site_energy_kwh: [100.0, 101.0],
                    },
                })
                .collect(),
            corpus_a_a3: A3FastDistanceSummary {
                single_value_within: 1,
                single_value_evaluated: 1,
                time_series_within: 1,
                time_series_evaluated: 1,
                range_cases: vec![A3RangeDistance {
                    range_case: "Case 600".to_string(),
                    metric: "annual_heating_kwh".to_string(),
                    value_kwh: 4434.0,
                    min_kwh: 3750.0,
                    max_kwh: 4980.0,
                    distance_kwh: 0.0,
                }],
                time_series: vec![A3TimeSeriesDistance {
                    case_id: "600".to_string(),
                    date: "February1".to_string(),
                    pearson: 0.99,
                    min_pearson: 0.879,
                    rmse_kwh: 0.14,
                    max_rmse_kwh: 0.4194,
                    inside: true,
                }],
            },
            corpus_c: CorpusCDistributionSummary {
                home_count: crate::metrics::CORPUS_C_HOME_COUNT,
                delivered_median: 0.04,
                delivered_p95: 0.04,
                site_median: 0.02,
                pooled_temp_rmse_c: 0.4,
                per_home_rmse_p95_c: 0.4,
                per_home,
            },
        }
    }

    fn envelope() -> Envelope {
        Envelope {
            schema_version: ENVELOPE_SCHEMA_VERSION,
            profile_contract_version: PROFILE_CONTRACT_VERSION.to_string(),
            build_identity: EnvelopeBuildIdentity {
                version: "0.1.0".to_string(),
                commit: Some("abc".to_string()),
                dirty: Some(false),
                profile: "release".to_string(),
                features: vec!["default".to_string()],
                rustc: "rustc test".to_string(),
            },
            date: "2026-12-31".to_string(),
            corpus_fingerprints: CorpusFingerprints {
                corpus_a: hash('b'),
                corpus_b: hash('c'),
                corpus_c: hash('d'),
                nist_measured: nist_hashes(),
            },
            corpus_a_etna_disposition: EtnaDispositionRecord {
                status: ETNA_PENDING_STATUS.to_string(),
                reason: "guard-zone boundary temperatures and constant film coefficients are not expressible".to_string(),
                owner_path: "tests/etna/mod.rs".to_string(),
            },
            pre_registered_ceilings_verdict: CeilingVerdict {
                passed: true,
                failures: Vec::new(),
            },
            observed_max_abs_error: ObservedMaxAbsError {
                hourly_load_mbe_abs: 0.04,
                hourly_zone_temp_rmse_k: 0.3,
                free_float_peak_delta_k: 0.5,
                free_float_min_delta_k: 0.4,
                delivered_energy_ratio: 0.05,
                delivered_energy_active_median: 0.02,
                corpus_c_delivered_median: 0.04,
                corpus_c_delivered_p95: 0.10,
                corpus_c_site_median: 0.02,
                corpus_c_pooled_temp_rmse_c: 0.4,
            },
            nzertf_measured_baseline: Some(baseline()),
            diagnostics: Some(diagnostics()),
        }
    }

    #[test]
    fn envelope_round_trips_through_a_temp_json_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fast-envelope.json");
        let original = envelope();
        original.save(&path).expect("save envelope");
        let loaded = Envelope::load(&path).expect("load envelope");
        assert_eq!(loaded, original);
        loaded.validate_committed().expect("committed validation");
        loaded
            .validate_against_corpus(&original.corpus_fingerprints)
            .expect("corpus fingerprints match");
    }

    #[test]
    fn envelope_rejects_unknown_observed_metric_fields() {
        let mut json = serde_json::to_value(envelope()).expect("serialize envelope");
        json["observed_max_abs_error"]["hourly_load_mbe_abs_typo"] = serde_json::Value::from(1.0);

        Envelope::from_json(&json.to_string())
            .expect_err("an unknown observed-metric field must not be silently ignored");
    }

    #[test]
    fn validation_rejects_non_finite_and_negative_envelope_fields() {
        let mut non_finite = envelope();
        non_finite.observed_max_abs_error.hourly_load_mbe_abs = f64::NAN;
        assert!(matches!(
            non_finite.validate(),
            Err(EnvelopeError::NonFinite { .. })
        ));

        let mut negative = envelope();
        negative.observed_max_abs_error.corpus_c_site_median = -0.1;
        assert!(matches!(
            negative.validate(),
            Err(EnvelopeError::Negative { .. })
        ));
    }

    #[test]
    fn validation_rejects_corpus_sha256_mismatch() {
        let pinned = envelope();
        let mut candidate = envelope();
        candidate.corpus_fingerprints.corpus_c = hash('e');
        let err = Envelope::verify_candidate_against_pinned(&pinned, &candidate)
            .expect_err("changed corpus fingerprint must fail");
        assert!(matches!(err, EnvelopeError::FingerprintMismatch { .. }));
        assert!(err.to_string().contains("corpus_c"), "{err}");

        let mut expected = pinned.corpus_fingerprints.clone();
        expected
            .nist_measured
            .insert("year1/Metadata-hour.csv".to_string(), hash('f'));
        let err = pinned
            .validate_against_corpus(&expected)
            .expect_err("changed NIST hash must fail");
        assert!(matches!(err, EnvelopeError::FingerprintMismatch { .. }));
    }

    #[test]
    fn validation_rejects_observed_error_exceeding_the_pinned_envelope() {
        let pinned = envelope();
        let mut candidate = envelope();
        candidate
            .observed_max_abs_error
            .delivered_energy_active_median = 0.03;
        let err = Envelope::verify_candidate_against_pinned(&pinned, &candidate)
            .expect_err("movement above the pinned envelope must fail");
        match &err {
            EnvelopeError::ExceedsPinned {
                metric,
                observed,
                pinned,
            } => {
                assert_eq!(metric, "delivered_energy_active_median");
                assert_eq!(*observed, 0.03);
                assert_eq!(*pinned, 0.02);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn validation_rejects_inconsistent_verdict_and_missing_ceilings_metric() {
        let mut inconsistent = envelope();
        inconsistent.pre_registered_ceilings_verdict.passed = false;
        assert!(inconsistent.validate().is_err());

        let mut exceeding = envelope();
        exceeding.observed_max_abs_error.hourly_load_mbe_abs = 0.11;
        assert!(exceeding.validate().is_err());

        let mut honest_failure = envelope();
        honest_failure.observed_max_abs_error.hourly_load_mbe_abs = 0.11;
        honest_failure.pre_registered_ceilings_verdict = CeilingVerdict {
            passed: false,
            failures: vec!["hourly_load_mbe_abs 0.11 exceeds 0.10".to_string()],
        };
        honest_failure
            .validate()
            .expect("an honest failing verdict is structurally valid");
    }

    #[test]
    fn committed_validation_requires_the_diagnostics_summary() {
        let mut missing = envelope();
        missing.diagnostics = None;

        assert!(missing.validate_committed().is_err());
    }

    #[test]
    fn committed_validation_requires_every_corpus_ab_fixture_diagnostic() {
        let mut incomplete = envelope();
        incomplete
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_ab_fixtures
            .truncate(1);

        let error = incomplete
            .validate_committed()
            .expect_err("a committed envelope must not omit Corpus A/B fixtures");
        assert!(error.to_string().contains("corpus_ab_fixtures"), "{error}");
    }

    #[test]
    fn validation_rejects_non_finite_or_inconsistent_diagnostics() {
        let mut non_finite = envelope();
        non_finite
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_c
            .per_home[0]
            .pooled_rmse_c = f64::NAN;
        assert!(matches!(
            non_finite.validate(),
            Err(EnvelopeError::NonFinite { .. })
        ));

        let mut wrong_count = envelope();
        wrong_count
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_c
            .home_count = 2;
        assert!(wrong_count.validate().is_err());

        let mut wrong_a3_count = envelope();
        wrong_a3_count
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_a_a3
            .single_value_evaluated = 2;
        assert!(wrong_a3_count.validate().is_err());

        let mut empty_ab = envelope();
        empty_ab
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_ab_fixtures
            .clear();
        assert!(empty_ab.validate().is_err());

        let mut non_finite_fixture = envelope();
        non_finite_fixture
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_ab_fixtures[0]
            .diagnostics
            .comfort_hours[1] = Some(f64::NAN);
        assert!(matches!(
            non_finite_fixture.validate(),
            Err(EnvelopeError::NonFinite { .. })
        ));
    }

    #[test]
    fn validation_rejects_incomplete_nzertf_baseline_entries() {
        let mut missing_profile = envelope();
        missing_profile
            .nzertf_measured_baseline
            .as_mut()
            .expect("baseline")
            .years[0]
            .profiles
            .remove("fast");
        assert!(missing_profile.validate().is_err());

        let mut missing_channel = envelope();
        missing_channel
            .nzertf_measured_baseline
            .as_mut()
            .expect("baseline")
            .years[1]
            .profiles
            .get_mut("accurate")
            .expect("accurate")
            .sensor_clean
            .sub_meters
            .remove("hvac");
        assert!(missing_channel.validate().is_err());

        let mut wrong_nist = envelope();
        wrong_nist
            .nzertf_measured_baseline
            .as_mut()
            .expect("baseline")
            .years[0]
            .nist_files
            .insert("Metadata-hour.csv".to_string(), hash('f'));
        assert!(wrong_nist.validate().is_err());
    }

    #[test]
    fn validation_rejects_negative_cvrmse_diagnostics() {
        let mut invalid = envelope();
        invalid
            .nzertf_measured_baseline
            .as_mut()
            .expect("baseline")
            .years[0]
            .profiles
            .get_mut("accurate")
            .expect("accurate")
            .sensor_clean
            .whole_home
            .get_mut("net_elec")
            .expect("net_elec")
            .cvrmse_hourly_pct = Some(-0.1);

        assert!(matches!(
            invalid.validate(),
            Err(EnvelopeError::Negative { .. })
        ));
    }

    #[test]
    fn pinned_verification_does_not_drop_the_measured_baseline() {
        let pinned = envelope();
        let mut candidate = envelope();
        candidate.nzertf_measured_baseline = None;

        let err = Envelope::verify_candidate_against_pinned(&pinned, &candidate)
            .expect_err("a candidate without the pinned measured baseline must fail");
        assert!(matches!(err, EnvelopeError::Invalid { .. }));
    }

    #[test]
    fn pinned_verification_does_not_drop_per_corpus_diagnostics() {
        let pinned = envelope();
        let mut candidate = envelope();
        candidate.diagnostics = None;

        let err = Envelope::verify_candidate_against_pinned(&pinned, &candidate)
            .expect_err("a candidate without the pinned per-corpus diagnostics must fail");
        assert!(matches!(err, EnvelopeError::Invalid { .. }));
    }

    #[test]
    fn committed_validation_requires_exactly_42_corpus_c_homes() {
        let mut candidate = envelope();
        let corpus_c = &mut candidate
            .diagnostics
            .as_mut()
            .expect("diagnostics")
            .corpus_c;
        corpus_c.home_count = 1;
        corpus_c.per_home.truncate(1);

        let err = candidate
            .validate_committed()
            .expect_err("a one-home distribution is not the committed 42-home Corpus C summary");
        assert!(matches!(err, EnvelopeError::Invalid { .. }));
    }

    #[test]
    fn saving_over_the_pinned_path_still_verifies_the_preexisting_envelope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fast-envelope.json");
        let pinned = envelope();
        pinned.save(&path).expect("save pinned envelope");
        let mut candidate = envelope();
        candidate
            .observed_max_abs_error
            .delivered_energy_active_median = 0.03;

        let err = candidate
            .save_and_verify(Some(&path), Some(&path))
            .expect_err("the candidate must be compared with the preexisting pinned values");
        assert!(matches!(err, EnvelopeError::ExceedsPinned { .. }));
        let after = Envelope::load(&path).expect("load envelope after rejected update");
        assert_eq!(
            after.observed_max_abs_error.delivered_energy_active_median,
            pinned.observed_max_abs_error.delivered_energy_active_median,
            "a rejected candidate must not overwrite the pinned declaration"
        );
    }

    #[test]
    fn measured_construction_records_failures_and_merges_adapter_json() {
        let observed = ObservedMaxAbsError {
            hourly_load_mbe_abs: 0.04,
            hourly_zone_temp_rmse_k: 0.3,
            free_float_peak_delta_k: 0.5,
            free_float_min_delta_k: 0.4,
            delivered_energy_ratio: 0.05,
            delivered_energy_active_median: 0.02,
            corpus_c_delivered_median: 0.04,
            corpus_c_delivered_p95: 0.10,
            corpus_c_site_median: 0.02,
            corpus_c_pooled_temp_rmse_c: 0.4,
        };
        let mut built = Envelope::from_measured(
            envelope().corpus_fingerprints,
            envelope().corpus_a_etna_disposition,
            observed,
            Vec::new(),
            None,
            Some(diagnostics()),
        )
        .expect("passing envelope builds");
        assert!(built.pre_registered_ceilings_verdict.passed);
        assert!(built.nzertf_measured_baseline.is_none());
        assert!(built.validate_committed().is_err());

        let baseline_json = serde_json::to_string(&baseline()).expect("serialize baseline");
        built
            .merge_nzertf_measured_json(&baseline_json)
            .expect("adapter JSON merges");
        built
            .validate_committed()
            .expect("merged envelope validates committed");

        let mut failing_observed = built.observed_max_abs_error.clone();
        failing_observed.corpus_c_site_median = 0.06;
        let failing = Envelope::from_measured(
            built.corpus_fingerprints.clone(),
            built.corpus_a_etna_disposition.clone(),
            failing_observed,
            Vec::new(),
            None,
            Some(diagnostics()),
        )
        .expect("honest failing envelope builds");
        assert!(!failing.pre_registered_ceilings_verdict.passed);
        assert!(!failing.pre_registered_ceilings_verdict.failures.is_empty());
    }
}
