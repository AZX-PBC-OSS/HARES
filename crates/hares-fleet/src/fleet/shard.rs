//! Balanced fleet shard planning and fragment paths.
//!
//! A shard plan tiles a fleet's in-order homes into contiguous balanced
//! ranges. The producer uses a shard's specification to slice its fleet and
//! to write the fragment manifest; the coordinator reads the same
//! specification in the manifest it validates.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use arrow::array::{
    Array, BooleanArray, Float64Array, Int64Array, ListArray, StringArray, StructArray,
    UInt32Array, UInt64Array,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::reader::FileReader;
use arrow::record_batch::RecordBatch;
use chrono::FixedOffset;
use hares_input::{Frequency, Selection};
use sha2::{Digest, Sha256};

use crate::fold::{
    Alignment, Coverage, FleetFold, FleetReport, FoldRows, HomesHealthRow, HomesRowBuilder,
    HomesTableRow,
};
use crate::memory::MemoryBudget;

use super::batch::decimal_len_i64;
use super::sim_budget::SimulationBudget;
use super::sink::{
    DeclaredAlignmentJson, FoldRowsJson, ManifestFileJson, ManifestJson, TimeGridAlignmentJson,
    TimeGridJson, fields_schema, hex_lower, homes_schema, periods_schema, schema_digest,
    values_schema,
};
use super::time_grid::{
    decide_fold_rows, instant_runs_share_whole_reference_period, instant_timestamp_representable,
};
use super::{FleetError, Result};

/// A directory holding one fragment's `manifest.json` and Arrow IPC files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentPath(pub PathBuf);

/// One shard's identity and its contiguous slice of the fleet's homes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetShardSpec {
    shard_index: usize,
    shard_count: usize,
    home_range: Range<usize>,
}

impl FleetShardSpec {
    /// The shard's zero-based position in the plan.
    #[must_use]
    pub const fn shard_index(&self) -> usize {
        self.shard_index
    }

    /// The number of shards in the plan.
    #[must_use]
    pub const fn shard_count(&self) -> usize {
        self.shard_count
    }

    /// The shard's half-open range of global home indices.
    #[must_use]
    pub const fn home_range(&self) -> &Range<usize> {
        &self.home_range
    }
}

/// A balanced contiguous partition of a fleet's homes across shards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetShardPlan {
    home_count: usize,
    shard_count: usize,
    ranges: Vec<FleetShardSpec>,
}

impl FleetShardPlan {
    /// Tiles `0..home_count` into `shard_count` contiguous ranges: the first
    /// `home_count % shard_count` shards hold one extra home.
    ///
    /// # Errors
    ///
    /// [`FleetError::InvalidShardPlan`] when `home_count` or `shard_count`
    /// is zero, or when `shard_count` exceeds `home_count`.
    pub fn contiguous(home_count: usize, shard_count: usize) -> Result<Self> {
        if home_count == 0 {
            return Err(FleetError::InvalidShardPlan {
                message: "a shard plan requires at least one home".to_string(),
            });
        }
        if shard_count == 0 {
            return Err(FleetError::InvalidShardPlan {
                message: "a shard plan requires at least one shard".to_string(),
            });
        }
        if shard_count > home_count {
            return Err(FleetError::InvalidShardPlan {
                message: format!(
                    "a shard plan cannot split {home_count} home(s) across {shard_count} shard(s): \
                     every shard must hold at least one home"
                ),
            });
        }
        let base = home_count / shard_count;
        let remainder = home_count % shard_count;
        let mut ranges = Vec::with_capacity(shard_count);
        let mut start = 0usize;
        for shard_index in 0..shard_count {
            let len = base + usize::from(shard_index < remainder);
            let end = start + len;
            ranges.push(FleetShardSpec {
                shard_index,
                shard_count,
                home_range: start..end,
            });
            start = end;
        }
        Ok(Self {
            home_count,
            shard_count,
            ranges,
        })
    }

    /// The number of homes the plan covers.
    #[must_use]
    pub const fn home_count(&self) -> usize {
        self.home_count
    }

    /// The number of shards in the plan.
    #[must_use]
    pub const fn shard_count(&self) -> usize {
        self.shard_count
    }

    /// Every shard specification in shard order.
    #[must_use]
    pub fn ranges(&self) -> &[FleetShardSpec] {
        &self.ranges
    }

    /// The shard containing `home_index`, or `None` when the index is past
    /// the plan's last home.
    #[must_use]
    pub fn shard_of(&self, home_index: usize) -> Option<&FleetShardSpec> {
        if home_index >= self.home_count {
            return None;
        }
        let position = self
            .ranges
            .partition_point(|spec| spec.home_range.end <= home_index);
        self.ranges.get(position)
    }
}

/// Options for [`FleetShardPlan::merge_shards`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct FleetMergeOptions {
    /// Optional caller-declared accounted-memory ceiling for the fold cells,
    /// retained result rows and opt-in failure-list allocations.
    pub memory_budget: Option<MemoryBudget>,
    /// Whether failed homes return [`FleetError::FleetRunFailures`] instead
    /// of a merged result when the global covered weight is non-zero.
    pub raise_on_failure: bool,
}

impl FleetMergeOptions {
    /// Default merge options: no budget and no failure raising.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the accounted-memory budget.
    #[must_use]
    pub fn with_memory_budget(mut self, budget: MemoryBudget) -> Self {
        self.memory_budget = Some(budget);
        self
    }

    /// Sets whether failed homes make the merge return [`FleetError::FleetRunFailures`].
    #[must_use]
    pub fn with_raise_on_failure(mut self, raise: bool) -> Self {
        self.raise_on_failure = raise;
        self
    }
}

/// The table-level outcome of a deterministic coordinator merge.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FleetMergedResult {
    /// The weighted fleet timeseries recomputed from the fragments' reduced rows.
    pub aggregate: RecordBatch,
    /// The weight behind each aggregate cell.
    pub covered_weight: RecordBatch,
    /// One row per home in global home-index order, matching the legacy homes table.
    pub homes: RecordBatch,
    /// The homes' weights by status, recomputed in global order.
    pub coverage: Coverage,
    /// The `ok` homes' count.
    pub n_succeeded: usize,
    /// The degraded homes' count.
    pub n_degraded: usize,
    /// The failed homes' count.
    pub n_failed: usize,
}

const FRAGMENT_FILE_NAMES: [&str; 6] = [
    "aggregate.arrow",
    "covered_weight.arrow",
    "fields.arrow",
    "homes.arrow",
    "periods.arrow",
    "values.arrow",
];

const ARROW_FILE_MAGIC: &[u8; 6] = b"ARROW1";
/// The coordinator's byte cap on one untrusted `manifest.json`.
const MAX_FRAGMENT_MANIFEST_BYTES: u64 = 1024 * 1024;
/// The decoder ceiling on a fragment's Arrow IPC footer and per-block
/// metadata before Arrow's reader allocates them.
const MAX_FRAGMENT_FOOTER_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FRAGMENT_BLOCK_METADATA_BYTES: u64 = 16 * 1024 * 1024;

struct LoadedFragment {
    directory: PathBuf,
    manifest: ManifestJson,
}

impl FleetShardPlan {
    /// Deterministically merges verified fragment directories described by
    /// this plan into table-level aggregate, covered-weight and homes tables
    /// bitwise equal to a single-process [`super::Fleet::simulate`] run.
    ///
    /// The coordinator holds no [`super::Fleet`] or dwelling configs: it
    /// validates every manifest structurally before opening data tables,
    /// validates global alignment/time-grid and selection parity, streams one
    /// fragment's Arrow IPC tables at a time while verifying every file's
    /// SHA-256, replays reduced per-home rows in global home-index order into
    /// the existing `FleetFold`, and applies the global zero-weight and
    /// `raise_on_failure` gates before finishing.
    ///
    /// # Errors
    ///
    /// [`FleetError::ShardCoverage`] when the fragment set does not exactly
    /// cover this plan, [`FleetError::MalformedShardFragment`] for any
    /// malformed or tampered manifest, file, hash, schema or row coordinate,
    /// [`FleetError::AlignmentRequired`] for undeclared multi-offset shards,
    /// [`FleetError::HeterogeneousTimeGrid`] for cross-shard time-grid
    /// disagreements and, under `Instant` alignment at non-`RunPeriod`
    /// frequencies, when the fleet-wide common window across every resolved
    /// home holds no whole reference period (or its checked intersection
    /// overflows), attributed to the fleet's first resolved reference home,
    /// [`FleetError::UnmatchedSelection`] for globally unmatched selection,
    /// [`FleetError::NoCoveredWeight`] at zero global covered weight,
    /// [`FleetError::FleetRunFailures`] with `raise_on_failure`, and
    /// [`FleetError::MemoryBudgetExceeded`] for a budget refusal.
    pub fn merge_shards(
        &self,
        report: &FleetReport,
        fragments: &[FragmentPath],
        options: FleetMergeOptions,
    ) -> Result<FleetMergedResult> {
        if fragments.len() != self.shard_count {
            return Err(FleetError::ShardCoverage {
                message: format!(
                    "the shard plan expects {} fragment(s) but {} were supplied",
                    self.shard_count,
                    fragments.len()
                ),
            });
        }
        let report_frequency = serde_json::to_value(report.frequency)
            .map_err(|err| malformed(format!("serializing the report frequency failed: {err}")))?;
        let mut loaded = Vec::with_capacity(fragments.len());
        for (position, fragment) in fragments.iter().enumerate() {
            let spec = &self.ranges[position];
            let manifest = load_and_validate_manifest(
                &fragment.0,
                position,
                self,
                spec,
                report,
                &report_frequency,
            )?;
            loaded.push(LoadedFragment {
                directory: fragment.0.clone(),
                manifest,
            });
        }
        let Some(first) = loaded.first() else {
            return Err(FleetError::ShardCoverage {
                message: "the shard plan expects at least one fragment".to_string(),
            });
        };
        for fragment in loaded.iter().skip(1) {
            if fragment.manifest.declared_alignment != first.manifest.declared_alignment {
                return Err(malformed(format!(
                    "fragment {}/{} declares alignment {:?}, not the first shard's {:?}",
                    fragment.manifest.shard_index,
                    fragment.manifest.shard_count,
                    fragment.manifest.declared_alignment,
                    first.manifest.declared_alignment
                )));
            }
            if fragment.manifest.schema_digest != first.manifest.schema_digest {
                return Err(malformed(format!(
                    "fragment {}/{} schema digest differs from the first shard's",
                    fragment.manifest.shard_index, fragment.manifest.shard_count
                )));
            }
        }
        let declared_alignment = declared_alignment_from_json(first.manifest.declared_alignment)?;
        let global_fold_rows = validate_global_alignment(report, &loaded, declared_alignment)?;
        validate_global_selection(report, &loaded)?;

        let mut simulation_budget = options.memory_budget.map(SimulationBudget::new);
        let builder_initial = HomesRowBuilder::projected_initial_bytes();
        if let Some(budget) = simulation_budget.as_mut() {
            budget.check_result_growth(
                0,
                builder_initial,
                None,
                None,
                0,
                "the merged homes table row-builder exceeds the memory budget".to_string(),
            )?;
            budget.add_result_bytes(builder_initial);
        }
        let mut homes_builder = HomesRowBuilder::new();
        let mut builder_projection = simulation_budget.is_some().then_some(builder_initial);
        let mut fold = FleetFold::new(global_fold_rows);
        let mut coverage = Coverage::default();
        let mut ok_count = 0usize;
        let mut degraded_count = 0usize;
        let mut failed_count = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut homes_processed = 0usize;

        for fragment in &loaded {
            replay_fragment(
                fragment,
                &mut fold,
                &mut homes_builder,
                &mut builder_projection,
                &mut coverage,
                &mut ok_count,
                &mut degraded_count,
                &mut failed_count,
                options.raise_on_failure,
                &mut failures,
                &mut simulation_budget,
                &mut homes_processed,
            )?;
        }

        let total_homes = self.home_count;
        if homes_processed != total_homes || homes_builder.rows() != total_homes {
            return Err(FleetError::ShardCoverage {
                message: format!(
                    "the fragments covered {homes_processed} home(s) but the plan expects \
                     {total_homes}"
                ),
            });
        }

        if coverage.weight_ok == 0.0 {
            let homes = homes_builder.finish(Some(0));
            return Err(FleetError::NoCoveredWeight {
                ok: ok_count,
                degraded: degraded_count,
                failed: failed_count,
                homes,
            });
        }
        if options.raise_on_failure && !failures.is_empty() {
            return Err(FleetError::FleetRunFailures { failures });
        }
        if let Some(budget) = &simulation_budget {
            budget.check_finish(fold.projected_finish_tables_bytes(), total_homes)?;
        }
        let (aggregate, covered_weight, periods) = fold.finish();
        let homes = homes_builder.finish(Some(periods));
        Ok(FleetMergedResult {
            aggregate,
            covered_weight,
            homes,
            coverage,
            n_succeeded: ok_count,
            n_degraded: degraded_count,
            n_failed: failed_count,
        })
    }
}

fn malformed(message: impl Into<String>) -> FleetError {
    FleetError::MalformedShardFragment {
        message: message.into(),
    }
}

fn coverage_error(message: impl Into<String>) -> FleetError {
    FleetError::ShardCoverage {
        message: message.into(),
    }
}

fn declared_alignment_from_json(alignment: DeclaredAlignmentJson) -> Result<Option<Alignment>> {
    match alignment {
        DeclaredAlignmentJson::Instant { utc_offset_s } => {
            let offset = FixedOffset::east_opt(utc_offset_s).ok_or_else(|| {
                malformed(format!(
                    "the manifest declares an unrepresentable UTC offset {utc_offset_s} s"
                ))
            })?;
            Ok(Some(Alignment::Instant(offset)))
        }
        DeclaredAlignmentJson::LocalClock => Ok(Some(Alignment::LocalClock)),
        DeclaredAlignmentJson::Undeclared => Ok(None),
    }
}

fn fold_rows_from_json(rows: FoldRowsJson) -> Result<FoldRows> {
    match rows {
        FoldRowsJson::Instant { utc_offset_s } => {
            let offset = FixedOffset::east_opt(utc_offset_s).ok_or_else(|| {
                malformed(format!(
                    "the manifest declares an unrepresentable fold UTC offset {utc_offset_s} s"
                ))
            })?;
            Ok(FoldRows::Instant(offset))
        }
        FoldRowsJson::LocalClock => Ok(FoldRows::LocalClock),
    }
}

fn load_and_validate_manifest(
    directory: &Path,
    position: usize,
    plan: &FleetShardPlan,
    spec: &FleetShardSpec,
    report: &FleetReport,
    report_frequency: &serde_json::Value,
) -> Result<ManifestJson> {
    let directory_meta = fs::symlink_metadata(directory).map_err(|err| {
        malformed(format!(
            "fragment {} path {} cannot be inspected: {err}",
            spec.shard_index(),
            directory.display()
        ))
    })?;
    if !directory_meta.is_dir() {
        return Err(malformed(format!(
            "fragment {} path {} is not a directory",
            spec.shard_index(),
            directory.display()
        )));
    }
    let manifest_path = directory.join("manifest.json");
    let mut manifest_file = open_fragment_file(&manifest_path, spec.shard_index(), "manifest")?;
    let manifest_meta = manifest_file.metadata().map_err(|err| {
        malformed(format!(
            "fragment {} manifest {} cannot be inspected: {err}",
            spec.shard_index(),
            manifest_path.display()
        ))
    })?;
    if manifest_meta.len() > MAX_FRAGMENT_MANIFEST_BYTES {
        return Err(malformed(format!(
            "fragment {} manifest {} is {} bytes, above the {MAX_FRAGMENT_MANIFEST_BYTES} byte \
             limit",
            spec.shard_index(),
            manifest_path.display(),
            manifest_meta.len()
        )));
    }
    let mut text = String::new();
    let read = (&mut manifest_file)
        .take(MAX_FRAGMENT_MANIFEST_BYTES.saturating_add(1))
        .read_to_string(&mut text)
        .map_err(|err| {
            malformed(format!(
                "fragment {} manifest {} cannot be read: {err}",
                spec.shard_index(),
                manifest_path.display()
            ))
        })?;
    if u64::try_from(read).unwrap_or(u64::MAX) > MAX_FRAGMENT_MANIFEST_BYTES {
        return Err(malformed(format!(
            "fragment {} manifest {} exceeds the {MAX_FRAGMENT_MANIFEST_BYTES} byte limit",
            spec.shard_index(),
            manifest_path.display()
        )));
    }
    let manifest: ManifestJson = serde_json::from_str(&text).map_err(|err| {
        malformed(format!(
            "fragment {} manifest {} is not a valid version-1 manifest: {err}",
            spec.shard_index(),
            manifest_path.display()
        ))
    })?;
    if manifest.format_version != 1 {
        return Err(malformed(format!(
            "fragment {} declares format_version {}, expected 1",
            spec.shard_index(),
            manifest.format_version
        )));
    }
    if !manifest.complete {
        return Err(malformed(format!(
            "fragment {} manifest is incomplete (complete: false)",
            spec.shard_index()
        )));
    }
    if manifest.shard_count != plan.shard_count {
        return Err(coverage_error(format!(
            "fragment {} declares shard_count {}, but the plan has {} shard(s)",
            spec.shard_index(),
            manifest.shard_count,
            plan.shard_count
        )));
    }
    if manifest.shard_index != position || manifest.shard_index != spec.shard_index() {
        return Err(coverage_error(format!(
            "fragment at position {position} declares shard_index {} but the plan expects shard {}",
            manifest.shard_index,
            spec.shard_index()
        )));
    }
    if manifest.first_home != spec.home_range().start
        || manifest.home_count != spec.home_range().len()
    {
        return Err(coverage_error(format!(
            "fragment {} covers homes {}..{}, but the plan expects {:?}",
            manifest.shard_index,
            manifest.first_home,
            manifest.first_home.saturating_add(manifest.home_count),
            spec.home_range()
        )));
    }
    validate_manifest_files(directory, &manifest)?;
    validate_manifest_fields(&manifest, report, report_frequency)?;
    Ok(manifest)
}

fn validate_manifest_files(directory: &Path, manifest: &ManifestJson) -> Result<()> {
    if manifest.files.len() != FRAGMENT_FILE_NAMES.len() {
        return Err(malformed(format!(
            "fragment {} lists {} file(s), expected {}",
            manifest.shard_index,
            manifest.files.len(),
            FRAGMENT_FILE_NAMES.len()
        )));
    }
    for (entry, expected_name) in manifest.files.iter().zip(FRAGMENT_FILE_NAMES) {
        validate_relative_path(&entry.path, manifest.shard_index)?;
        if entry.path != expected_name {
            return Err(malformed(format!(
                "fragment {} lists file {:?}, expected {:?} in path-sorted order",
                manifest.shard_index, entry.path, expected_name
            )));
        }
        if entry.sha256.len() != 64
            || !entry
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(malformed(format!(
                "fragment {} file {} has a malformed SHA-256 digest",
                manifest.shard_index, entry.path
            )));
        }
        let path = directory.join(&entry.path);
        let file = open_fragment_file(&path, manifest.shard_index, &entry.path)?;
        let metadata = file.metadata().map_err(|err| {
            malformed(format!(
                "fragment {} file {} cannot be inspected: {err}",
                manifest.shard_index,
                path.display()
            ))
        })?;
        if metadata.len() != entry.byte_len {
            return Err(malformed(format!(
                "fragment {} file {} has {} bytes, but the manifest lists {}",
                manifest.shard_index,
                entry.path,
                metadata.len(),
                entry.byte_len
            )));
        }
    }
    Ok(())
}

fn validate_relative_path(path: &str, shard_index: usize) -> Result<()> {
    let mut components = Path::new(path).components();
    let safe = matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(name)), None) if name == std::ffi::OsStr::new(path)
    ) && !path.is_empty()
        && !path.contains('/')
        && !path.contains('\\');
    if !safe {
        return Err(malformed(format!(
            "fragment {shard_index} lists unsafe relative file path {path:?}"
        )));
    }
    Ok(())
}

fn validate_manifest_fields(
    manifest: &ManifestJson,
    report: &FleetReport,
    report_frequency: &serde_json::Value,
) -> Result<()> {
    let alignment = declared_alignment_from_json(manifest.declared_alignment)?;
    let _ = fold_rows_from_json(manifest.fold_rows)?;
    let expected_digest = schema_digest(report, alignment).map_err(|err| {
        malformed(format!(
            "computing the schema digest for fragment {} failed: {err}",
            manifest.shard_index
        ))
    })?;
    if manifest.schema_digest != expected_digest {
        return Err(malformed(format!(
            "fragment {} schema digest does not match the report's selection, frequency and \
             health policy",
            manifest.shard_index
        )));
    }
    if manifest.report_frequency != *report_frequency {
        return Err(malformed(format!(
            "fragment {} report_frequency does not match the report frequency",
            manifest.shard_index
        )));
    }
    for pair in manifest.resolved_offsets_s.windows(2) {
        if pair[1] <= pair[0] {
            return Err(malformed(format!(
                "fragment {} resolved_offsets_s must be strictly ascending and unique",
                manifest.shard_index
            )));
        }
    }
    for &offset_s in &manifest.resolved_offsets_s {
        if FixedOffset::east_opt(offset_s).is_none() {
            return Err(malformed(format!(
                "fragment {} resolved offset {offset_s} s is unrepresentable",
                manifest.shard_index
            )));
        }
    }
    for pair in manifest.selection_matched_names.windows(2) {
        if pair[1] <= pair[0] {
            return Err(malformed(format!(
                "fragment {} selection_matched_names must be sorted, unique and ascending",
                manifest.shard_index
            )));
        }
    }
    let has_resolved_reference = !manifest.resolved_offsets_s.is_empty();
    if manifest.time_grid.is_some() != has_resolved_reference {
        return Err(malformed(format!(
            "fragment {} time_grid presence disagrees with its resolved offsets: a shard with a \
             resolved reference must carry its grid, and a shard without one must carry null",
            manifest.shard_index
        )));
    }
    if let Some(grid) = &manifest.time_grid {
        validate_time_grid_shape(grid, manifest)?;
    }
    Ok(())
}

fn validate_time_grid_shape(grid: &TimeGridJson, manifest: &ManifestJson) -> Result<()> {
    if grid.duration_s <= 0 || grid.time_res_s <= 0 {
        return Err(malformed(format!(
            "fragment {} time_grid duration_s and time_res_s must be positive",
            manifest.shard_index
        )));
    }
    let matches_alignment = match manifest.declared_alignment {
        DeclaredAlignmentJson::Instant { .. } => {
            grid.alignment_kind == TimeGridAlignmentJson::Instant
        }
        DeclaredAlignmentJson::LocalClock => {
            grid.alignment_kind == TimeGridAlignmentJson::LocalClock
        }
        DeclaredAlignmentJson::Undeclared => grid.alignment_kind == TimeGridAlignmentJson::Implicit,
    };
    if !matches_alignment {
        return Err(malformed(format!(
            "fragment {} time_grid alignment_kind {:?} does not match its declared alignment \
             {:?}",
            manifest.shard_index, grid.alignment_kind, manifest.declared_alignment
        )));
    }
    match grid.alignment_kind {
        TimeGridAlignmentJson::Instant => {
            let (Some(min_start), Some(max_start)) = (grid.min_start_utc_s, grid.max_start_utc_s)
            else {
                return Err(malformed(format!(
                    "fragment {} instant time_grid requires min_start_utc_s and max_start_utc_s",
                    manifest.shard_index
                )));
            };
            if grid.naive_start_ms.is_some() || min_start > max_start {
                return Err(malformed(format!(
                    "fragment {} instant time_grid has an invalid field shape",
                    manifest.shard_index
                )));
            }
        }
        TimeGridAlignmentJson::LocalClock | TimeGridAlignmentJson::Implicit => {
            if grid.naive_start_ms.is_none()
                || grid.min_start_utc_s.is_some()
                || grid.max_start_utc_s.is_some()
            {
                return Err(malformed(format!(
                    "fragment {} local-clock/implicit time_grid requires naive_start_ms only",
                    manifest.shard_index
                )));
            }
            if grid
                .naive_start_ms
                .is_some_and(|naive| chrono::DateTime::from_timestamp_millis(naive).is_none())
            {
                return Err(malformed(format!(
                    "fragment {} local-clock/implicit time_grid naive_start_ms is unrepresentable",
                    manifest.shard_index
                )));
            }
        }
    }
    Ok(())
}

fn validate_global_alignment(
    report: &FleetReport,
    fragments: &[LoadedFragment],
    declared_alignment: Option<Alignment>,
) -> Result<FoldRows> {
    let mut offsets: Vec<i32> = fragments
        .iter()
        .flat_map(|fragment| fragment.manifest.resolved_offsets_s.iter().copied())
        .collect();
    offsets.sort_unstable();
    offsets.dedup();
    let offset_options: Vec<Option<FixedOffset>> = offsets
        .iter()
        .map(|&offset_s| {
            Some(FixedOffset::east_opt(offset_s).expect("manifest offsets were validated"))
        })
        .collect();
    let global_fold_rows = decide_fold_rows(&offset_options, declared_alignment)?;
    let instant_offset_s = match declared_alignment {
        Some(Alignment::Instant(offset)) => offset.local_minus_utc(),
        Some(Alignment::LocalClock) | None => 0,
    };
    for fragment in fragments {
        let manifest = &fragment.manifest;
        let empty_undeclared = manifest.declared_alignment == DeclaredAlignmentJson::Undeclared
            && manifest.resolved_offsets_s.is_empty();
        if empty_undeclared {
            if let Some(grid) = &manifest.time_grid {
                return Err(FleetError::HeterogeneousTimeGrid {
                    bldg_id: grid.reference_bldg_id,
                });
            }
            if let Some((_, bldg_id)) = first_entered_fold(&fragment.directory, manifest)? {
                return Err(FleetError::HeterogeneousTimeGrid { bldg_id });
            }
            continue;
        }
        let shard_fold_rows = fold_rows_from_json(manifest.fold_rows)?;
        if shard_fold_rows != global_fold_rows {
            let bldg_id = match &manifest.time_grid {
                Some(grid) => grid.reference_bldg_id,
                None => first_home_bldg_id(&fragment.directory, manifest)?,
            };
            return Err(FleetError::HeterogeneousTimeGrid { bldg_id });
        }
    }
    let grids: Vec<&TimeGridJson> = fragments
        .iter()
        .filter_map(|fragment| fragment.manifest.time_grid.as_ref())
        .collect();
    if let Some(reference) = grids.first() {
        for grid in grids.iter().skip(1) {
            if grid.duration_s != reference.duration_s || grid.time_res_s != reference.time_res_s {
                return Err(FleetError::HeterogeneousTimeGrid {
                    bldg_id: grid.reference_bldg_id,
                });
            }
            if grid.alignment_kind != reference.alignment_kind {
                return Err(malformed(
                    "the fragments' time grids disagree on their alignment kind",
                ));
            }
            if matches!(
                grid.alignment_kind,
                TimeGridAlignmentJson::LocalClock | TimeGridAlignmentJson::Implicit
            ) && grid.naive_start_ms != reference.naive_start_ms
            {
                return Err(FleetError::HeterogeneousTimeGrid {
                    bldg_id: grid.reference_bldg_id,
                });
            }
        }
        match reference.alignment_kind {
            TimeGridAlignmentJson::Instant => {
                if declared_alignment
                    .is_none_or(|alignment| !matches!(alignment, Alignment::Instant(_)))
                {
                    return Err(malformed(
                        "an instant time grid requires a declared instant alignment",
                    ));
                }
                if matches!(report.frequency, Frequency::RunPeriod) {
                    let mut reference_instant: Option<i64> = None;
                    for grid in &grids {
                        let min_start = grid
                            .min_start_utc_s
                            .expect("instant time grid shape was validated");
                        let max_start = grid
                            .max_start_utc_s
                            .expect("instant time grid shape was validated");
                        if !instant_timestamp_representable(min_start, instant_offset_s)
                            || !instant_timestamp_representable(max_start, instant_offset_s)
                        {
                            return Err(FleetError::HeterogeneousTimeGrid {
                                bldg_id: grid.reference_bldg_id,
                            });
                        }
                        if min_start != max_start {
                            return Err(FleetError::HeterogeneousTimeGrid {
                                bldg_id: grid.reference_bldg_id,
                            });
                        }
                        match reference_instant {
                            None => reference_instant = Some(min_start),
                            Some(instant) if instant != min_start => {
                                return Err(FleetError::HeterogeneousTimeGrid {
                                    bldg_id: grid.reference_bldg_id,
                                });
                            }
                            Some(_) => {}
                        }
                    }
                } else {
                    let starts = grids.iter().flat_map(|grid| {
                        [
                            grid.min_start_utc_s
                                .expect("instant time grid shape was validated"),
                            grid.max_start_utc_s
                                .expect("instant time grid shape was validated"),
                        ]
                    });
                    let shares = instant_runs_share_whole_reference_period(
                        starts,
                        reference.duration_s,
                        &report.frequency,
                        instant_offset_s,
                    )
                    .unwrap_or(false);
                    if !shares {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: reference.reference_bldg_id,
                        });
                    }
                }
            }
            TimeGridAlignmentJson::LocalClock | TimeGridAlignmentJson::Implicit => {}
        }
    }
    Ok(global_fold_rows)
}

fn validate_global_selection(report: &FleetReport, fragments: &[LoadedFragment]) -> Result<()> {
    let matched: BTreeSet<&str> = fragments
        .iter()
        .flat_map(|fragment| {
            fragment
                .manifest
                .selection_matched_names
                .iter()
                .map(String::as_str)
        })
        .collect();
    let pattern_matched = fragments
        .iter()
        .any(|fragment| fragment.manifest.selection_pattern_matched);
    let unmatched = match &report.selection {
        Selection::Named(names) => {
            let missing: Vec<String> = names
                .iter()
                .filter(|name| !matched.contains(name.as_str()))
                .cloned()
                .collect();
            (!missing.is_empty()).then_some(missing)
        }
        Selection::Pattern(pattern) => (!pattern_matched).then(|| vec![pattern.clone()]),
        Selection::Verbosity(_) | Selection::Diagnostics => None,
    };
    if let Some(names) = unmatched {
        return Err(FleetError::UnmatchedSelection { names });
    }
    Ok(())
}

fn file_entry<'a>(manifest: &'a ManifestJson, name: &str) -> Result<&'a ManifestFileJson> {
    manifest
        .files
        .iter()
        .find(|entry| entry.path == name)
        .ok_or_else(|| {
            malformed(format!(
                "fragment {} manifest lacks the {} entry",
                manifest.shard_index, name
            ))
        })
}

fn open_fragment_file(path: &Path, shard_index: usize, label: &str) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|err| {
        malformed(format!(
            "fragment {shard_index} {label} {} cannot be opened: {err}",
            path.display()
        ))
    })?;
    let metadata = file.metadata().map_err(|err| {
        malformed(format!(
            "fragment {shard_index} {label} {} cannot be inspected: {err}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(malformed(format!(
            "fragment {shard_index} {label} {} must be a regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn validate_arrow_block(
    block: &arrow::ipc::Block,
    block_index: usize,
    kind: &str,
    footer_start: u64,
    shard_index: usize,
    path: &Path,
) -> Result<()> {
    let fail = |reason: String| {
        malformed(format!(
            "fragment {shard_index} file {} is not readable Arrow IPC: {reason}",
            path.display()
        ))
    };
    let offset = u64::try_from(block.offset()).map_err(|_| {
        fail(format!(
            "{kind} block {block_index} has negative offset {}",
            block.offset()
        ))
    })?;
    if offset < ARROW_FILE_MAGIC.len() as u64 {
        return Err(fail(format!(
            "{kind} block {block_index} offset {offset} overlaps the Arrow file header"
        )));
    }
    let metadata_len = block.metaDataLength();
    if metadata_len < 0 {
        return Err(fail(format!(
            "{kind} block {block_index} has negative metadata length {metadata_len}"
        )));
    }
    let metadata_len = u64::try_from(metadata_len).map_err(|_| {
        fail(format!(
            "{kind} block {block_index} metadata length overflows"
        ))
    })?;
    if metadata_len > MAX_FRAGMENT_BLOCK_METADATA_BYTES {
        return Err(fail(format!(
            "{kind} block {block_index} metadata length {metadata_len} exceeds the \
             {MAX_FRAGMENT_BLOCK_METADATA_BYTES} byte decoder limit"
        )));
    }
    let body_len = block.bodyLength();
    if body_len < 0 {
        return Err(fail(format!(
            "{kind} block {block_index} has negative body length {body_len}"
        )));
    }
    let body_len = u64::try_from(body_len)
        .map_err(|_| fail(format!("{kind} block {block_index} body length overflows")))?;
    let total = metadata_len
        .checked_add(body_len)
        .ok_or_else(|| fail(format!("{kind} block {block_index} length overflows")))?;
    let end = offset
        .checked_add(total)
        .ok_or_else(|| fail(format!("{kind} block {block_index} span overflows")))?;
    if end > footer_start {
        return Err(fail(format!(
            "{kind} block {block_index} ends at byte {end}, past the footer start {footer_start}"
        )));
    }
    Ok(())
}

fn validate_arrow_ipc_layout(file: &mut File, path: &Path, shard_index: usize) -> Result<()> {
    let fail = |reason: String| {
        malformed(format!(
            "fragment {shard_index} file {} is not readable Arrow IPC: {reason}",
            path.display()
        ))
    };
    let file_len = file
        .metadata()
        .map_err(|err| fail(format!("metadata cannot be read: {err}")))?
        .len();
    if file_len < 16 {
        return Err(fail(format!(
            "file length {file_len} is shorter than the Arrow IPC header and trailer"
        )));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|err| fail(format!("cannot seek to header magic: {err}")))?;
    let mut magic = [0u8; 6];
    file.read_exact(&mut magic)
        .map_err(|err| fail(format!("cannot read header magic: {err}")))?;
    if &magic != ARROW_FILE_MAGIC {
        return Err(fail("missing Arrow file header magic".to_string()));
    }
    file.seek(SeekFrom::End(-10))
        .map_err(|err| fail(format!("cannot seek to footer trailer: {err}")))?;
    let mut trailer = [0u8; 10];
    file.read_exact(&mut trailer)
        .map_err(|err| fail(format!("cannot read footer trailer: {err}")))?;
    if &trailer[4..] != ARROW_FILE_MAGIC {
        return Err(fail(
            "Arrow file does not contain correct footer magic".to_string(),
        ));
    }
    let footer_len_signed = i32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    if footer_len_signed < 0 {
        return Err(fail(format!(
            "invalid negative footer length {footer_len_signed}"
        )));
    }
    let footer_len = u64::try_from(footer_len_signed)
        .map_err(|_| fail("footer length overflows".to_string()))?;
    if footer_len > MAX_FRAGMENT_FOOTER_BYTES {
        return Err(fail(format!(
            "declared footer length {footer_len} exceeds the {MAX_FRAGMENT_FOOTER_BYTES} byte \
             decoder limit"
        )));
    }
    let trailer_start = file_len
        .checked_sub(10)
        .ok_or_else(|| fail("file length underflows the footer trailer".to_string()))?;
    let footer_start = trailer_start.checked_sub(footer_len).ok_or_else(|| {
        fail(format!(
            "declared footer length {footer_len} exceeds file length {file_len}"
        ))
    })?;
    if footer_start < ARROW_FILE_MAGIC.len() as u64 {
        return Err(fail(
            "declared footer overlaps the Arrow file header".to_string(),
        ));
    }
    let footer_len_usize = usize::try_from(footer_len)
        .map_err(|_| fail("footer length does not fit this platform".to_string()))?;
    let mut footer_bytes = vec![0u8; footer_len_usize];
    file.seek(SeekFrom::Start(footer_start))
        .map_err(|err| fail(format!("cannot seek to footer: {err}")))?;
    file.read_exact(&mut footer_bytes)
        .map_err(|err| fail(format!("cannot read footer: {err}")))?;
    let footer = arrow::ipc::root_as_footer(&footer_bytes)
        .map_err(|err| fail(format!("invalid footer flatbuffer: {err}")))?;
    if footer.schema().is_none() {
        return Err(fail("footer carries no schema".to_string()));
    }
    let record_batches = footer
        .recordBatches()
        .ok_or_else(|| fail("footer carries no record batch blocks".to_string()))?;
    for (index, block) in record_batches.iter().enumerate() {
        validate_arrow_block(
            block,
            index,
            "record batch",
            footer_start,
            shard_index,
            path,
        )?;
    }
    if let Some(dictionaries) = footer.dictionaries() {
        for (index, block) in dictionaries.iter().enumerate() {
            validate_arrow_block(block, index, "dictionary", footer_start, shard_index, path)?;
        }
    }
    Ok(())
}

fn open_verified_arrow_file(directory: &Path, manifest: &ManifestJson, name: &str) -> Result<File> {
    let entry = file_entry(manifest, name)?;
    let path = directory.join(name);
    let mut file = open_fragment_file(&path, manifest.shard_index, name)?;
    let metadata = file.metadata().map_err(|err| {
        malformed(format!(
            "fragment {} file {} cannot be inspected: {err}",
            manifest.shard_index,
            path.display()
        ))
    })?;
    if metadata.len() != entry.byte_len {
        return Err(malformed(format!(
            "fragment {} file {} has {} bytes, but the manifest lists {}",
            manifest.shard_index,
            entry.path,
            metadata.len(),
            entry.byte_len
        )));
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|err| {
            malformed(format!(
                "fragment {} file {} could not be read: {err}",
                manifest.shard_index,
                path.display()
            ))
        })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        hasher.update(&buffer[..read]);
    }
    if total != entry.byte_len {
        return Err(malformed(format!(
            "fragment {} file {} streamed {total} byte(s), manifest lists {}",
            manifest.shard_index, entry.path, entry.byte_len
        )));
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if hex_lower(&digest) != entry.sha256 {
        return Err(malformed(format!(
            "fragment {} file {} SHA-256 does not match the manifest",
            manifest.shard_index, entry.path
        )));
    }
    file.seek(SeekFrom::Start(0)).map_err(|err| {
        malformed(format!(
            "fragment {} file {} could not be rewound: {err}",
            manifest.shard_index,
            path.display()
        ))
    })?;
    validate_arrow_ipc_layout(&mut file, &path, manifest.shard_index)?;
    file.seek(SeekFrom::Start(0)).map_err(|err| {
        malformed(format!(
            "fragment {} file {} could not be rewound: {err}",
            manifest.shard_index,
            path.display()
        ))
    })?;
    Ok(file)
}

fn open_arrow_ipc(
    directory: &Path,
    manifest: &ManifestJson,
    name: &str,
    expected_schema: Option<&Schema>,
) -> Result<FileReader<BufReader<File>>> {
    let file = open_verified_arrow_file(directory, manifest, name)?;
    let path = directory.join(name);
    let reader = FileReader::try_new(BufReader::new(file), None).map_err(|err| {
        malformed(format!(
            "fragment {} file {} is not readable Arrow IPC: {err}",
            manifest.shard_index,
            path.display()
        ))
    })?;
    if let Some(expected_schema) = expected_schema
        && reader.schema().as_ref() != expected_schema
    {
        return Err(malformed(format!(
            "fragment {} file {name} carries an unexpected Arrow schema",
            manifest.shard_index
        )));
    }
    Ok(reader)
}

struct FragmentCursor {
    shard_index: usize,
    file_name: &'static str,
    reader: FileReader<BufReader<File>>,
    batch: Option<RecordBatch>,
    row: usize,
    total_rows: u64,
}

impl FragmentCursor {
    fn open(
        directory: &Path,
        manifest: &ManifestJson,
        file_name: &'static str,
        expected_schema: &Schema,
    ) -> Result<Self> {
        let reader = open_arrow_ipc(directory, manifest, file_name, Some(expected_schema))?;
        let mut cursor = Self {
            shard_index: manifest.shard_index,
            file_name,
            reader,
            batch: None,
            row: 0,
            total_rows: 0,
        };
        cursor.load_next_batch()?;
        Ok(cursor)
    }

    fn load_next_batch(&mut self) -> Result<()> {
        loop {
            match self.reader.next() {
                None => {
                    self.batch = None;
                    self.row = 0;
                    return Ok(());
                }
                Some(Err(err)) => {
                    return Err(malformed(format!(
                        "fragment {} file {} could not be read: {err}",
                        self.shard_index, self.file_name
                    )));
                }
                Some(Ok(batch)) => {
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    self.total_rows = self
                        .total_rows
                        .saturating_add(u64::try_from(batch.num_rows()).unwrap_or(u64::MAX));
                    self.batch = Some(batch);
                    self.row = 0;
                    return Ok(());
                }
            }
        }
    }

    fn has_row(&self) -> bool {
        self.batch.is_some()
    }

    fn current(&self) -> (&RecordBatch, usize) {
        (
            self.batch.as_ref().expect("the cursor has a current row"),
            self.row,
        )
    }

    fn advance(&mut self) -> Result<bool> {
        if let Some(batch) = &self.batch {
            self.row += 1;
            if self.row < batch.num_rows() {
                return Ok(true);
            }
        }
        self.load_next_batch()?;
        Ok(self.batch.is_some())
    }

    fn finish_row_count(self, manifest: &ManifestJson) -> Result<()> {
        let entry = file_entry(manifest, self.file_name)?;
        if self.total_rows != entry.row_count {
            return Err(malformed(format!(
                "fragment {} file {} holds {} row(s), manifest lists {}",
                manifest.shard_index, self.file_name, self.total_rows, entry.row_count
            )));
        }
        Ok(())
    }
}

fn column<'a, T: 'static>(
    batch: &'a RecordBatch,
    index: usize,
    file: &str,
    field: &str,
) -> Result<&'a T> {
    batch
        .column(index)
        .as_any()
        .downcast_ref::<T>()
        .ok_or_else(|| {
            malformed(format!(
                "fragment file {file} column {field} has an unexpected Arrow type"
            ))
        })
}

fn required_string<'a>(
    array: &'a StringArray,
    row: usize,
    file: &str,
    field: &str,
) -> Result<&'a str> {
    if array.is_null(row) {
        return Err(malformed(format!(
            "fragment file {file} column {field} is null at row {row}"
        )));
    }
    Ok(array.value(row))
}

fn required_bool(array: &BooleanArray, row: usize, file: &str, field: &str) -> Result<bool> {
    if array.is_null(row) {
        return Err(malformed(format!(
            "fragment file {file} column {field} is null at row {row}"
        )));
    }
    Ok(array.value(row))
}

fn required_i64(array: &Int64Array, row: usize, file: &str, field: &str) -> Result<i64> {
    if array.is_null(row) {
        return Err(malformed(format!(
            "fragment file {file} column {field} is null at row {row}"
        )));
    }
    Ok(array.value(row))
}

fn required_u64(array: &UInt64Array, row: usize, file: &str, field: &str) -> Result<u64> {
    if array.is_null(row) {
        return Err(malformed(format!(
            "fragment file {file} column {field} is null at row {row}"
        )));
    }
    Ok(array.value(row))
}

fn required_u32(array: &UInt32Array, row: usize, file: &str, field: &str) -> Result<u32> {
    if array.is_null(row) {
        return Err(malformed(format!(
            "fragment file {file} column {field} is null at row {row}"
        )));
    }
    Ok(array.value(row))
}

fn visit_metadata(
    batch: &RecordBatch,
    row: usize,
    mut visit: impl FnMut(&str, &str),
) -> Result<()> {
    let list = column::<ListArray>(batch, 4, "fields.arrow", "metadata")?;
    if list.is_null(row) {
        return Err(malformed(format!(
            "fields.arrow metadata list is null at row {row}"
        )));
    }
    let offsets = list.value_offsets();
    let start = usize::try_from(offsets[row])
        .map_err(|_| malformed("fields.arrow metadata list has a negative offset"))?;
    let end = usize::try_from(offsets[row + 1])
        .map_err(|_| malformed("fields.arrow metadata list has a negative offset"))?;
    let values = list.values();
    let structs = values
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| malformed("fields.arrow metadata values are not a struct array"))?;
    let keys = structs
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| malformed("fields.arrow metadata keys are not Utf8"))?;
    let vals = structs
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| malformed("fields.arrow metadata values are not Utf8"))?;
    if end < start || end > keys.len() {
        return Err(malformed(format!(
            "fields.arrow metadata offsets are malformed at row {row}"
        )));
    }
    let mut previous: Option<&str> = None;
    for entry in start..end {
        if structs.is_null(entry) || keys.is_null(entry) || vals.is_null(entry) {
            return Err(malformed(format!(
                "fields.arrow metadata entry is null at row {row}"
            )));
        }
        let key = keys.value(entry);
        if previous.is_some_and(|prior| key <= prior) {
            return Err(malformed(format!(
                "fields.arrow metadata keys are not sorted and unique at row {row}"
            )));
        }
        previous = Some(key);
        let value = vals.value(entry);
        if key == "enum_labels" {
            crate::fold::parse_enum_labels_count(value)?;
        }
        visit(key, value);
    }
    Ok(())
}

fn projected_field_bytes(batch: &RecordBatch, row: usize, name: &str) -> Result<u64> {
    let mut bytes = u64::try_from(std::mem::size_of::<Field>())
        .unwrap_or(u64::MAX)
        .saturating_add(u64::try_from(name.len()).unwrap_or(u64::MAX));
    visit_metadata(batch, row, |key, value| {
        let entry = u64::try_from(std::mem::size_of::<(String, String)>())
            .unwrap_or(u64::MAX)
            .saturating_add(16)
            .saturating_add(u64::try_from(key.len()).unwrap_or(u64::MAX))
            .saturating_add(u64::try_from(value.len()).unwrap_or(u64::MAX));
        bytes = bytes.saturating_add(entry);
    })?;
    Ok(bytes)
}

fn extract_metadata(batch: &RecordBatch, row: usize) -> Result<HashMap<String, String>> {
    let mut metadata = HashMap::new();
    visit_metadata(batch, row, |key, value| {
        metadata.insert(key.to_string(), value.to_string());
    })?;
    Ok(metadata)
}

fn home_index_of(cursor: &FragmentCursor) -> Result<usize> {
    let (batch, row) = cursor.current();
    let home_index = required_u64(
        column::<UInt64Array>(batch, 0, cursor.file_name, "home_index")?,
        row,
        cursor.file_name,
        "home_index",
    )?;
    usize::try_from(home_index).map_err(|_| {
        malformed(format!(
            "fragment {} file {} home_index {home_index} overflows this platform",
            cursor.shard_index, cursor.file_name
        ))
    })
}

fn first_entered_fold(directory: &Path, manifest: &ManifestJson) -> Result<Option<(usize, i64)>> {
    let expected_schema = homes_schema();
    let reader = open_arrow_ipc(directory, manifest, "homes.arrow", Some(&expected_schema))?;
    for batch in reader {
        let batch = batch.map_err(|err| {
            malformed(format!(
                "fragment {} file homes.arrow could not be read: {err}",
                manifest.shard_index
            ))
        })?;
        let home_indices = column::<UInt64Array>(&batch, 0, "homes.arrow", "home_index")?;
        let bldg_ids = column::<Int64Array>(&batch, 1, "homes.arrow", "bldg_id")?;
        let entered = column::<BooleanArray>(&batch, 6, "homes.arrow", "entered_fold")?;
        for row in 0..batch.num_rows() {
            if required_bool(entered, row, "homes.arrow", "entered_fold")? {
                let home_index = required_u64(home_indices, row, "homes.arrow", "home_index")?;
                let home_index = usize::try_from(home_index).map_err(|_| {
                    malformed("homes.arrow home_index overflows this platform".to_string())
                })?;
                let bldg_id = required_i64(bldg_ids, row, "homes.arrow", "bldg_id")?;
                return Ok(Some((home_index, bldg_id)));
            }
        }
    }
    Ok(None)
}

fn first_home_bldg_id(directory: &Path, manifest: &ManifestJson) -> Result<i64> {
    let expected_schema = homes_schema();
    let mut reader = open_arrow_ipc(directory, manifest, "homes.arrow", Some(&expected_schema))?;
    for batch in reader.by_ref() {
        let batch = batch.map_err(|err| {
            malformed(format!(
                "fragment {} file homes.arrow could not be read: {err}",
                manifest.shard_index
            ))
        })?;
        if batch.num_rows() > 0 {
            let bldg_ids = column::<Int64Array>(&batch, 1, "homes.arrow", "bldg_id")?;
            return required_i64(bldg_ids, 0, "homes.arrow", "bldg_id");
        }
    }
    Ok(manifest
        .time_grid
        .as_ref()
        .map_or(0, |grid| grid.reference_bldg_id))
}

fn count_ipc_rows(directory: &Path, manifest: &ManifestJson, name: &str) -> Result<()> {
    let entry = file_entry(manifest, name)?;
    let path = directory.join(name);
    let reader = open_arrow_ipc(directory, manifest, name, None)?;
    let mut rows = 0u64;
    for batch in reader {
        let batch = batch.map_err(|err| {
            malformed(format!(
                "fragment {} file {} could not be read: {err}",
                manifest.shard_index,
                path.display()
            ))
        })?;
        rows = rows.saturating_add(u64::try_from(batch.num_rows()).unwrap_or(u64::MAX));
    }
    if rows != entry.row_count {
        return Err(malformed(format!(
            "fragment {} file {name} holds {rows} row(s), manifest lists {}",
            manifest.shard_index, entry.row_count
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn replay_fragment(
    fragment: &LoadedFragment,
    fold: &mut FleetFold,
    homes_builder: &mut HomesRowBuilder,
    builder_projection: &mut Option<u64>,
    coverage: &mut Coverage,
    ok_count: &mut usize,
    degraded_count: &mut usize,
    failed_count: &mut usize,
    raise_on_failure: bool,
    failures: &mut Vec<String>,
    simulation_budget: &mut Option<SimulationBudget>,
    homes_processed: &mut usize,
) -> Result<()> {
    let directory = &fragment.directory;
    let manifest = &fragment.manifest;
    count_ipc_rows(directory, manifest, "aggregate.arrow")?;
    count_ipc_rows(directory, manifest, "covered_weight.arrow")?;

    let mut homes_cursor =
        FragmentCursor::open(directory, manifest, "homes.arrow", &homes_schema())?;
    let mut fields_cursor =
        FragmentCursor::open(directory, manifest, "fields.arrow", &fields_schema())?;
    let mut periods_cursor =
        FragmentCursor::open(directory, manifest, "periods.arrow", &periods_schema())?;
    let mut values_cursor =
        FragmentCursor::open(directory, manifest, "values.arrow", &values_schema())?;

    let mut local_homes = 0usize;
    while homes_cursor.has_row() {
        if local_homes >= manifest.home_count {
            return Err(malformed(format!(
                "fragment {} homes.arrow holds more than the {} home(s) its manifest declares",
                manifest.shard_index, manifest.home_count
            )));
        }
        let expected_home_index = manifest
            .first_home
            .checked_add(local_homes)
            .ok_or_else(|| malformed("manifest first_home plus home count overflows"))?;
        let (home_index, bldg_id, weight, status, reason, steps, entered_fold, metrics, health) = {
            let (batch, row) = homes_cursor.current();
            let home_index_array = column::<UInt64Array>(batch, 0, "homes.arrow", "home_index")?;
            let bldg_array = column::<Int64Array>(batch, 1, "homes.arrow", "bldg_id")?;
            let weight_array = column::<Float64Array>(batch, 2, "homes.arrow", "weight")?;
            let status_array = column::<StringArray>(batch, 3, "homes.arrow", "status")?;
            let reason_array = column::<StringArray>(batch, 4, "homes.arrow", "reason")?;
            let steps_array = column::<Int64Array>(batch, 5, "homes.arrow", "steps")?;
            let entered_array = column::<BooleanArray>(batch, 6, "homes.arrow", "entered_fold")?;
            let has_metrics_array = column::<BooleanArray>(batch, 7, "homes.arrow", "has_metrics")?;
            let total_energy_array =
                column::<Float64Array>(batch, 8, "homes.arrow", "total_energy_kwh")?;
            let peak_power_array =
                column::<Float64Array>(batch, 9, "homes.arrow", "peak_power_kw")?;
            let has_health_array = column::<BooleanArray>(batch, 10, "homes.arrow", "has_health")?;
            let home_index = required_u64(home_index_array, row, "homes.arrow", "home_index")?;
            let home_index = usize::try_from(home_index)
                .map_err(|_| malformed("homes.arrow home_index overflows this platform"))?;
            if home_index != expected_home_index {
                return Err(malformed(format!(
                    "fragment {} homes.arrow row {local_homes} has home_index {home_index}, \
                     expected {expected_home_index}",
                    manifest.shard_index
                )));
            }
            let bldg_id = required_i64(bldg_array, row, "homes.arrow", "bldg_id")?;
            if weight_array.is_null(row) {
                return Err(malformed("homes.arrow weight is null"));
            }
            let weight = weight_array.value(row);
            if hares_input::classify_sample_weight(weight)
                == hares_input::SampleWeightClass::Invalid
            {
                return Err(malformed(format!(
                    "fragment {} home {home_index} has invalid weight {weight}",
                    manifest.shard_index
                )));
            }
            let status = required_string(status_array, row, "homes.arrow", "status")?;
            let status_is_ok = match status {
                "ok" => true,
                "degraded" | "failed" => false,
                other => {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} has unknown status {other:?}",
                        manifest.shard_index
                    )));
                }
            };
            let reason = if reason_array.is_null(row) {
                None
            } else {
                Some(reason_array.value(row))
            };
            if status_is_ok != reason.is_none() {
                return Err(malformed(format!(
                    "fragment {} home {home_index} status {status:?} disagrees with its reason",
                    manifest.shard_index
                )));
            }
            let steps = required_i64(steps_array, row, "homes.arrow", "steps")?;
            let steps = u64::try_from(steps).map_err(|_| {
                malformed(format!(
                    "fragment {} home {home_index} has negative steps {steps}",
                    manifest.shard_index
                ))
            })?;
            let entered_fold = required_bool(entered_array, row, "homes.arrow", "entered_fold")?;
            let has_metrics = required_bool(has_metrics_array, row, "homes.arrow", "has_metrics")?;
            let metrics = if has_metrics {
                if total_energy_array.is_null(row) || peak_power_array.is_null(row) {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} has_metrics but a null metric value",
                        manifest.shard_index
                    )));
                }
                Some((total_energy_array.value(row), peak_power_array.value(row)))
            } else {
                if !total_energy_array.is_null(row) || !peak_power_array.is_null(row) {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} has no metrics but non-null metric values",
                        manifest.shard_index
                    )));
                }
                None
            };
            let has_health = required_bool(has_health_array, row, "homes.arrow", "has_health")?;
            let health = if has_health {
                let mut counters = [0u64; 8];
                for (slot, counter) in counters.iter_mut().enumerate() {
                    let array =
                        column::<Int64Array>(batch, 11 + slot, "homes.arrow", "health counter")?;
                    let value = required_i64(array, row, "homes.arrow", "health counter")?;
                    *counter = u64::try_from(value).map_err(|_| {
                        malformed(format!(
                            "fragment {} home {home_index} has a negative health counter",
                            manifest.shard_index
                        ))
                    })?;
                }
                let discarded_array = column::<Float64Array>(
                    batch,
                    19,
                    "homes.arrow",
                    "health_discarded_state_energy_wh",
                )?;
                if discarded_array.is_null(row) {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} has_health but null discarded energy",
                        manifest.shard_index
                    )));
                }
                Some(HomesHealthRow {
                    counters,
                    discarded_state_energy_wh: discarded_array.value(row),
                })
            } else {
                for slot in 0..8usize {
                    let array =
                        column::<Int64Array>(batch, 11 + slot, "homes.arrow", "health counter")?;
                    if !array.is_null(row) {
                        return Err(malformed(format!(
                            "fragment {} home {home_index} has no health but a non-null counter",
                            manifest.shard_index
                        )));
                    }
                }
                let discarded_array = column::<Float64Array>(
                    batch,
                    19,
                    "homes.arrow",
                    "health_discarded_state_energy_wh",
                )?;
                if !discarded_array.is_null(row) {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} has no health but non-null discarded \
                         energy",
                        manifest.shard_index
                    )));
                }
                None
            };
            (
                home_index,
                bldg_id,
                weight,
                status,
                reason,
                steps,
                entered_fold,
                metrics,
                health,
            )
        };

        let mut pending_table_bytes = 0u64;
        let mut fields: Vec<Field> = Vec::new();
        let mut field_names: Vec<String> = Vec::new();
        if fields_cursor.has_row() {
            let next_home = home_index_of(&fields_cursor)?;
            if next_home < home_index {
                return Err(malformed(format!(
                    "fragment {} fields.arrow is out of order at home {next_home}",
                    manifest.shard_index
                )));
            }
        }
        while fields_cursor.has_row() {
            let field_home = home_index_of(&fields_cursor)?;
            if field_home > home_index {
                break;
            }
            if field_home < home_index {
                return Err(malformed(format!(
                    "fragment {} fields.arrow repeats or disorders home {field_home}",
                    manifest.shard_index
                )));
            }
            let (name, nullable, estimated_bytes) = {
                let (batch, row) = fields_cursor.current();
                let field_index = required_u32(
                    column::<UInt32Array>(batch, 1, "fields.arrow", "field_index")?,
                    row,
                    "fields.arrow",
                    "field_index",
                )?;
                let expected_field = u32::try_from(fields.len())
                    .map_err(|_| malformed("a home's field list exceeds UInt32 indices"))?;
                if field_index != expected_field {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} field_index {field_index} is not \
                         contiguous (expected {expected_field})",
                        manifest.shard_index
                    )));
                }
                let name_array = column::<StringArray>(batch, 2, "fields.arrow", "name")?;
                let nullable_array = column::<BooleanArray>(batch, 3, "fields.arrow", "nullable")?;
                let name = required_string(name_array, row, "fields.arrow", "name")?;
                let nullable = required_bool(nullable_array, row, "fields.arrow", "nullable")?;
                let estimated_bytes = projected_field_bytes(batch, row, name)?;
                (name, nullable, estimated_bytes)
            };
            // Charge the name index's owned key and vector slot beside the
            // Field's own name allocation.
            let estimated_bytes = estimated_bytes
                .saturating_add(u64::try_from(std::mem::size_of::<String>()).unwrap_or(u64::MAX))
                .saturating_add(u64::try_from(name.len()).unwrap_or(u64::MAX));
            if let Some(budget) = simulation_budget.as_ref() {
                budget.check_result_growth(
                    pending_table_bytes,
                    estimated_bytes,
                    Some(home_index),
                    Some(bldg_id),
                    *homes_processed,
                    format!(
                        "reconstructing home {home_index}'s field list exceeds the memory budget"
                    ),
                )?;
            }
            let (batch, row) = fields_cursor.current();
            let metadata = extract_metadata(batch, row)?;
            let field =
                Field::new(name.to_string(), DataType::Float64, nullable).with_metadata(metadata);
            if fields.len() == fields.capacity() {
                fields.reserve_exact(1);
            }
            fields.push(field);
            if field_names.len() == field_names.capacity() {
                field_names.reserve_exact(1);
            }
            field_names.push(name.to_string());
            pending_table_bytes = pending_table_bytes.saturating_add(estimated_bytes);
            fields_cursor.advance()?;
        }

        field_names.sort_unstable();
        if let Some(duplicate) = field_names.windows(2).find(|pair| pair[0] == pair[1]) {
            let name = &duplicate[0];
            return Err(malformed(format!(
                "fragment {} home {home_index} declares duplicate field name {name:?}",
                manifest.shard_index
            )));
        }

        let field_count = fields.len();
        let fields_u32 = u32::try_from(field_count)
            .map_err(|_| malformed("a home's field list exceeds UInt32 indices"))?;
        let period_entry_overhead = u64::try_from(
            std::mem::size_of::<i64>() + std::mem::size_of::<Vec<Option<f64>>>() + 64,
        )
        .unwrap_or(u64::MAX);
        let row_cell_bytes = u64::try_from(
            field_count
                .checked_mul(std::mem::size_of::<Option<f64>>())
                .ok_or_else(|| {
                    malformed(format!(
                        "fragment {} home {home_index} period * field allocation overflows",
                        manifest.shard_index
                    ))
                })?,
        )
        .map_err(|_| malformed("period * field allocation overflows"))?;
        let mut table: BTreeMap<i64, Vec<Option<f64>>> = BTreeMap::new();
        let mut last_period_key: Option<i64> = None;
        if periods_cursor.has_row() {
            let next_home = home_index_of(&periods_cursor)?;
            if next_home < home_index {
                return Err(malformed(format!(
                    "fragment {} periods.arrow is out of order at home {next_home}",
                    manifest.shard_index
                )));
            }
        }
        while periods_cursor.has_row() {
            let period_home = home_index_of(&periods_cursor)?;
            if period_home > home_index {
                break;
            }
            if period_home < home_index {
                return Err(malformed(format!(
                    "fragment {} periods.arrow repeats or disorders home {period_home}",
                    manifest.shard_index
                )));
            }
            let period_key = {
                let (batch, row) = periods_cursor.current();
                required_i64(
                    column::<Int64Array>(batch, 1, "periods.arrow", "period_key_s")?,
                    row,
                    "periods.arrow",
                    "period_key_s",
                )?
            };
            if last_period_key.is_some_and(|prior| period_key <= prior) {
                return Err(malformed(format!(
                    "fragment {} home {home_index} period_key_s is not unique and ascending",
                    manifest.shard_index
                )));
            }
            last_period_key = Some(period_key);
            let next_period_count = table.len().saturating_add(1);
            let cell_count = next_period_count.checked_mul(field_count).ok_or_else(|| {
                malformed(format!(
                    "fragment {} home {home_index}'s periods * fields allocation overflows",
                    manifest.shard_index
                ))
            })?;
            let cell_bytes = u64::try_from(cell_count)
                .unwrap_or(u64::MAX)
                .checked_mul(u64::try_from(std::mem::size_of::<Option<f64>>()).unwrap_or(u64::MAX))
                .ok_or_else(|| {
                    malformed(format!(
                        "fragment {} home {home_index}'s periods * fields allocation overflows",
                        manifest.shard_index
                    ))
                })?;
            if cell_bytes > u64::try_from(isize::MAX).unwrap_or(u64::MAX) {
                return Err(malformed(format!(
                    "fragment {} home {home_index}'s periods * fields allocation exceeds the \
                     platform vector bound",
                    manifest.shard_index
                )));
            }
            let growth = period_entry_overhead.saturating_add(row_cell_bytes);
            if let Some(budget) = simulation_budget.as_ref() {
                budget.check_result_growth(
                    pending_table_bytes,
                    growth,
                    Some(home_index),
                    Some(bldg_id),
                    *homes_processed,
                    format!(
                        "reconstructing home {home_index}'s reduced period table exceeds the \
                         memory budget"
                    ),
                )?;
            }
            table.insert(period_key, vec![None; field_count]);
            pending_table_bytes = pending_table_bytes.saturating_add(growth);
            periods_cursor.advance()?;
        }

        let mut values_periods_seen = 0usize;
        let mut current_value_period: Option<i64> = None;
        let mut next_field_index = 0u32;
        if values_cursor.has_row() {
            let next_home = home_index_of(&values_cursor)?;
            if next_home < home_index {
                return Err(malformed(format!(
                    "fragment {} values.arrow is out of order at home {next_home}",
                    manifest.shard_index
                )));
            }
        }
        while values_cursor.has_row() {
            let value_home = home_index_of(&values_cursor)?;
            if value_home > home_index {
                break;
            }
            if value_home < home_index {
                return Err(malformed(format!(
                    "fragment {} values.arrow repeats or disorders home {value_home}",
                    manifest.shard_index
                )));
            }
            let (period_key, field_index, value) = {
                let (batch, row) = values_cursor.current();
                let period_key = required_i64(
                    column::<Int64Array>(batch, 1, "values.arrow", "period_key_s")?,
                    row,
                    "values.arrow",
                    "period_key_s",
                )?;
                let field_index = required_u32(
                    column::<UInt32Array>(batch, 2, "values.arrow", "field_index")?,
                    row,
                    "values.arrow",
                    "field_index",
                )?;
                let value_array = column::<Float64Array>(batch, 3, "values.arrow", "value")?;
                let value = if value_array.is_null(row) {
                    None
                } else {
                    Some(value_array.value(row))
                };
                (period_key, field_index, value)
            };
            if field_count == 0 || table.is_empty() {
                return Err(malformed(format!(
                    "fragment {} home {home_index} has a value cell for an empty field/period table",
                    manifest.shard_index
                )));
            }
            match current_value_period {
                Some(period) if period_key == period => {
                    if field_index != next_field_index {
                        return Err(malformed(format!(
                            "fragment {} home {home_index} has a duplicate or missing cell at \
                             period {period_key} field {field_index}",
                            manifest.shard_index
                        )));
                    }
                }
                Some(previous) if period_key < previous => {
                    return Err(malformed(format!(
                        "fragment {} home {home_index} values.arrow is out of order",
                        manifest.shard_index
                    )));
                }
                previous => {
                    if let Some(previous) = previous
                        && next_field_index != fields_u32
                    {
                        return Err(malformed(format!(
                            "fragment {} home {home_index} period {previous} is missing cells",
                            manifest.shard_index
                        )));
                    }
                    if field_index != 0 {
                        return Err(malformed(format!(
                            "fragment {} home {home_index} period {period_key} is missing its \
                             first cell",
                            manifest.shard_index
                        )));
                    }
                    if !table.contains_key(&period_key) {
                        return Err(malformed(format!(
                            "fragment {} home {home_index} has a value for unknown period \
                             {period_key}",
                            manifest.shard_index
                        )));
                    }
                    values_periods_seen = values_periods_seen.saturating_add(1);
                    current_value_period = Some(period_key);
                }
            }
            if field_index >= fields_u32 {
                return Err(malformed(format!(
                    "fragment {} home {home_index} has field_index {field_index} out of range",
                    manifest.shard_index
                )));
            }
            let row_values = table
                .get_mut(&period_key)
                .expect("the period was validated");
            row_values[usize::try_from(field_index).expect("u32 fits usize")] = value;
            next_field_index = field_index
                .checked_add(1)
                .ok_or_else(|| malformed("values.arrow field_index overflows".to_string()))?;
            values_cursor.advance()?;
        }
        if current_value_period.is_some() && next_field_index != fields_u32 {
            return Err(malformed(format!(
                "fragment {} home {home_index} has an incomplete final period",
                manifest.shard_index
            )));
        }
        if field_count > 0 && values_periods_seen != table.len() {
            return Err(malformed(format!(
                "fragment {} home {home_index} is missing value rows for {} period(s)",
                manifest.shard_index,
                table.len().saturating_sub(values_periods_seen)
            )));
        }
        let expected_entered_fold = status == "ok" && !table.is_empty();
        if entered_fold != expected_entered_fold {
            return Err(malformed(format!(
                "fragment {} home {home_index} entered_fold {entered_fold} disagrees with its \
                 status and reduced table",
                manifest.shard_index
            )));
        }

        if entered_fold {
            let growth = fold
                .projected_growth_bytes(home_index, weight, &fields, &table)
                .map_err(|err| {
                    malformed(format!(
                        "fragment {} home {home_index} cannot fold: {err}",
                        manifest.shard_index
                    ))
                })?;
            if let Some(budget) = simulation_budget.as_ref() {
                budget.check_fold_growth(
                    pending_table_bytes,
                    growth,
                    home_index,
                    bldg_id,
                    *homes_processed,
                )?;
            }
            fold.fold_home(home_index, weight, &fields, &table)
                .map_err(|err| {
                    malformed(format!(
                        "fragment {} home {home_index} cannot fold: {err}",
                        manifest.shard_index
                    ))
                })?;
            if let Some(budget) = simulation_budget.as_mut() {
                budget.add_fold_bytes(growth);
            }
        }
        coverage.weight_total += weight;
        match status {
            "ok" => {
                coverage.weight_ok += weight;
                *ok_count += 1;
            }
            "degraded" => {
                coverage.weight_degraded += weight;
                *degraded_count += 1;
            }
            "failed" => {
                coverage.weight_failed += weight;
                *failed_count += 1;
            }
            _ => unreachable!("status was validated above"),
        }

        if raise_on_failure && status == "failed" {
            let reason = reason.expect("failed homes carry a reason");
            let line_len = 5 + decimal_len_i64(bldg_id) + 2 + reason.len();
            let vector_growth = if failures.len() == failures.capacity() {
                u64::try_from(std::mem::size_of::<String>()).unwrap_or(u64::MAX)
            } else {
                0
            };
            let growth = u64::try_from(line_len)
                .unwrap_or(u64::MAX)
                .saturating_add(vector_growth);
            if let Some(budget) = simulation_budget.as_ref() {
                budget.check_failure_string_growth(
                    pending_table_bytes,
                    growth,
                    home_index,
                    bldg_id,
                    *homes_processed,
                )?;
            }
            if failures.len() == failures.capacity() {
                failures.reserve_exact(1);
            }
            let mut line = String::with_capacity(line_len);
            let _ = write!(&mut line, "home {bldg_id}: {reason}");
            failures.push(line);
            if let Some(budget) = simulation_budget.as_mut() {
                budget.add_result_bytes(growth);
            }
        }

        let row = HomesTableRow {
            bldg_id,
            weight,
            status,
            reason,
            steps,
            periods_folded: 0,
            entered_fold,
            metrics,
            health,
        };
        if let (Some(budget), Some(previous)) = (
            simulation_budget.as_mut(),
            builder_projection.as_ref().copied(),
        ) {
            let after = homes_builder.projected_bytes_after(&row);
            let growth = after.saturating_sub(previous);
            budget.check_result_growth(
                pending_table_bytes,
                growth,
                Some(home_index),
                Some(bldg_id),
                *homes_processed,
                format!(
                    "retaining the merged homes table row for home {home_index} exceeds the \
                     memory budget"
                ),
            )?;
            homes_builder.push(row);
            budget.add_result_bytes(growth);
            *builder_projection = Some(after);
        } else {
            homes_builder.push(row);
        }

        *homes_processed += 1;
        local_homes += 1;
        homes_cursor.advance()?;
    }

    if local_homes != manifest.home_count {
        return Err(malformed(format!(
            "fragment {} homes.arrow holds {local_homes} home(s), manifest declares {}",
            manifest.shard_index, manifest.home_count
        )));
    }
    if fields_cursor.has_row() {
        return Err(malformed(format!(
            "fragment {} fields.arrow has rows beyond the manifest's home count",
            manifest.shard_index
        )));
    }
    if periods_cursor.has_row() {
        return Err(malformed(format!(
            "fragment {} periods.arrow has rows beyond the manifest's home count",
            manifest.shard_index
        )));
    }
    if values_cursor.has_row() {
        return Err(malformed(format!(
            "fragment {} values.arrow has rows beyond the manifest's home count",
            manifest.shard_index
        )));
    }
    homes_cursor.finish_row_count(manifest)?;
    fields_cursor.finish_row_count(manifest)?;
    periods_cursor.finish_row_count(manifest)?;
    values_cursor.finish_row_count(manifest)?;
    Ok(())
}
