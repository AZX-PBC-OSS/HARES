//! Streaming fleet result sinks and the canonical Arrow IPC fragment writer.
//!
//! A sink receives each home outcome in global order, then the shard-local
//! aggregate and covered-weight tables once the fold closes. The internal
//! Arrow IPC writer behind `Fleet::simulate_to_fragment` streams one home's
//! rows at a time into six Arrow IPC files, then publishes a complete
//! `manifest.json` with schema digest and per-file SHA-256 hashes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanBuilder, Float64Builder, Int64Builder, ListBuilder, StringBuilder,
    StructBuilder, UInt32Builder, UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Fields, Schema};
use arrow::ipc::writer::FileWriter;
use arrow::record_batch::RecordBatch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::fold::{FleetReport, HomeClosureTelemetry};
use crate::memory::{MemoryBudget, finished_memory_usage};

use super::shard::FleetShardSpec;
use super::time_grid::{TimeGridAlignmentKind, TimeGridSpec};
use super::{FleetError, HomeStatus, Result};

/// One home's outcome as a [`FleetResultSink`] receives it.
pub struct FleetHomeRecord<'a> {
    /// The home's global index in the full fleet.
    pub home_index: usize,
    /// The home's building id.
    pub bldg_id: i64,
    /// The home's sample weight.
    pub weight: f64,
    /// The run's status; degraded and failed carry their reason.
    pub status: &'a HomeStatus,
    /// Steps the home ran; zero for a home that failed to build or run.
    pub steps: u64,
    /// Whether the home entered the fleet fold (`ok` with a non-empty table).
    pub entered_fold: bool,
    /// The run's metrics, when requested.
    pub metrics: Option<&'a hares_core::RunMetrics>,
    /// The run's energy-closure telemetry.
    pub closure: Option<HomeClosureTelemetry>,
    /// The run's health counters, when the home ran.
    pub health: Option<&'a hares_core::RunHealth>,
    /// The folded variables' fields in original order.
    pub fields: &'a [Field],
    /// The home's reduced period table, keyed by period start key.
    pub table: &'a BTreeMap<i64, Vec<Option<f64>>>,
}

impl FleetHomeRecord<'_> {
    /// `None` for an `ok` home; the reason string for a degraded or failed
    /// home, derived from its status rather than stored separately.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self.status {
            HomeStatus::Ok => None,
            HomeStatus::Degraded(reason) | HomeStatus::Failed(reason) => Some(reason.as_str()),
        }
    }
}

/// A streaming destination for fleet simulation outcomes.
pub trait FleetResultSink {
    /// Receives one home's outcome in global home-index order, including
    /// degraded and failed homes.
    ///
    /// # Errors
    ///
    /// A sink may abort the run by returning its own [`FleetError`].
    fn on_home(&mut self, home: FleetHomeRecord<'_>) -> Result<()>;

    /// Receives the shard-local aggregate and covered-weight tables once the
    /// fold has closed.
    ///
    /// # Errors
    ///
    /// A sink may fail to retain the tables.
    fn on_aggregate(&mut self, aggregate: &RecordBatch, covered_weight: &RecordBatch)
    -> Result<()>;

    /// Conservative retained sink bytes at a chunk boundary. The default is
    /// zero, leaving custom retention caller-owned.
    fn accounted_bytes(&self) -> u64 {
        0
    }

    /// Completes the sink after the aggregate has been delivered.
    ///
    /// # Errors
    ///
    /// A sink may fail while publishing or finalizing its output.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// The summary of one `simulate_to_sink` or `simulate_to_fragment` run.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FleetRunSummary {
    /// Number of homes in the run.
    pub homes: usize,
    /// The homes' weights by status.
    pub coverage: crate::fold::Coverage,
    /// The `ok` homes' count.
    pub n_succeeded: usize,
    /// The degraded homes' count.
    pub n_degraded: usize,
    /// The failed homes' count.
    pub n_failed: usize,
    /// The chunk size the run actually used after budget clamping.
    pub effective_chunk_size: usize,
    /// The largest number of home outcomes alive at once.
    pub peak_live_home_results: usize,
    /// The finished run's accounted memory usage, captured once at run end.
    pub memory_usage: crate::memory::FleetMemoryUsage,
}

impl FleetRunSummary {
    /// Builds the run summary with the final-result zeroing usage semantics:
    /// no live home/fold/shared/checkpoint bytes remain, `result_bytes` is
    /// the sink's final retained bytes, and the diagnostic process-memory
    /// reading is taken once here.
    #[expect(
        clippy::too_many_arguments,
        reason = "the summary constructor takes every public summary field and its budget"
    )]
    pub(super) fn new(
        homes: usize,
        coverage: crate::fold::Coverage,
        n_succeeded: usize,
        n_degraded: usize,
        n_failed: usize,
        effective_chunk_size: usize,
        peak_live_home_results: usize,
        memory_budget: Option<MemoryBudget>,
        result_bytes: u64,
    ) -> Self {
        let memory_usage = finished_memory_usage(homes, memory_budget, result_bytes);
        Self {
            homes,
            coverage,
            n_succeeded,
            n_degraded,
            n_failed,
            effective_chunk_size,
            peak_live_home_results,
            memory_usage,
        }
    }
}

/// Manifest metadata that only the simulation knows: the declared report,
/// alignment, time grid, selection match results, and shard slice.
#[derive(Debug, Clone)]
pub(super) struct FragmentManifestMetadata {
    pub(super) report: FleetReport,
    pub(super) chunk_size: usize,
    pub(super) declared_alignment: Option<crate::fold::Alignment>,
    pub(super) fold_rows: crate::fold::FoldRows,
    pub(super) time_grid: Option<TimeGridSpec>,
    pub(super) resolved_offsets_s: Vec<i32>,
    pub(super) selection_matched_names: Vec<String>,
    pub(super) selection_pattern_matched: bool,
    pub(super) shard_index: usize,
    pub(super) shard_count: usize,
    pub(super) first_home: usize,
    pub(super) home_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum DeclaredAlignmentJson {
    Instant { utc_offset_s: i32 },
    LocalClock,
    Undeclared,
}

impl DeclaredAlignmentJson {
    fn from_alignment(alignment: Option<crate::fold::Alignment>) -> Self {
        match alignment {
            Some(crate::fold::Alignment::Instant(offset)) => Self::Instant {
                utc_offset_s: offset.local_minus_utc(),
            },
            Some(crate::fold::Alignment::LocalClock) => Self::LocalClock,
            None => Self::Undeclared,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum FoldRowsJson {
    Instant { utc_offset_s: i32 },
    LocalClock,
}

impl FoldRowsJson {
    fn from_rows(rows: crate::fold::FoldRows) -> Self {
        match rows {
            crate::fold::FoldRows::Instant(offset) => Self::Instant {
                utc_offset_s: offset.local_minus_utc(),
            },
            crate::fold::FoldRows::LocalClock => Self::LocalClock,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TimeGridAlignmentJson {
    Instant,
    LocalClock,
    Implicit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimeGridJson {
    pub(super) duration_s: i64,
    pub(super) time_res_s: i64,
    pub(super) alignment_kind: TimeGridAlignmentJson,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) naive_start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) min_start_utc_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_start_utc_s: Option<i64>,
    pub(super) reference_bldg_id: i64,
}

impl TimeGridJson {
    fn from_spec(spec: &TimeGridSpec) -> Self {
        let alignment_kind = match spec.alignment_kind {
            TimeGridAlignmentKind::Instant => TimeGridAlignmentJson::Instant,
            TimeGridAlignmentKind::LocalClock => TimeGridAlignmentJson::LocalClock,
            TimeGridAlignmentKind::Implicit => TimeGridAlignmentJson::Implicit,
        };
        Self {
            duration_s: spec.duration_s,
            time_res_s: spec.time_res_s,
            alignment_kind,
            naive_start_ms: spec.naive_start_ms,
            min_start_utc_s: spec.min_start_utc_s,
            max_start_utc_s: spec.max_start_utc_s,
            reference_bldg_id: spec.reference_bldg_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestFileJson {
    pub(super) path: String,
    pub(super) byte_len: u64,
    pub(super) row_count: u64,
    pub(super) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestJson {
    pub(super) format_version: u32,
    pub(super) shard_index: usize,
    pub(super) shard_count: usize,
    pub(super) first_home: usize,
    pub(super) home_count: usize,
    pub(super) chunk_size: usize,
    pub(super) report_frequency: Value,
    pub(super) declared_alignment: DeclaredAlignmentJson,
    pub(super) fold_rows: FoldRowsJson,
    pub(super) time_grid: Option<TimeGridJson>,
    pub(super) resolved_offsets_s: Vec<i32>,
    pub(super) selection_matched_names: Vec<String>,
    pub(super) selection_pattern_matched: bool,
    pub(super) schema_digest: String,
    pub(super) files: Vec<ManifestFileJson>,
    pub(super) complete: bool,
}

/// Canonical recursively key-sorted JSON bytes for the schema digest input:
/// no insignificant whitespace, arrays in declared order, and only
/// null/integer/bool/string/array/object values admitted.
fn canonical_json(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                let _ = write!(out, "{integer}");
            } else if let Some(integer) = number.as_u64() {
                let _ = write!(out, "{integer}");
            } else {
                return Err(FleetError::FleetSink {
                    operation: "canonical schema digest",
                    source: Box::new(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the schema digest admits no non-integer number: {number}"),
                    )),
                });
            }
        }
        Value::String(string) => {
            let encoded = serde_json::to_string(string).map_err(json_sink_error)?;
            out.push_str(&encoded);
        }
        Value::Array(items) => {
            out.push('[');
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    out.push(',');
                }
                canonical_json(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (position, key) in keys.into_iter().enumerate() {
                if position > 0 {
                    out.push(',');
                }
                let encoded_key = serde_json::to_string(key).map_err(json_sink_error)?;
                out.push_str(&encoded_key);
                out.push(':');
                canonical_json(map.get(key).expect("the key came from this map"), out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn json_sink_error(err: serde_json::Error) -> FleetError {
    FleetError::FleetSink {
        operation: "serialize fragment JSON",
        source: Box::new(err),
    }
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// The canonical schema digest of one fragment: SHA-256 over the canonical
/// JSON form of the fragment format version, declared alignment, and the
/// report's selection, frequency and health policy. Derived fold alignment
/// and time-grid values are deliberately excluded.
pub(super) fn schema_digest(
    report: &FleetReport,
    declared_alignment: Option<crate::fold::Alignment>,
) -> Result<String> {
    let selection = serde_json::to_value(&report.selection).map_err(json_sink_error)?;
    let frequency = serde_json::to_value(report.frequency).map_err(json_sink_error)?;
    let health_policy = serde_json::to_value(&report.health_policy).map_err(json_sink_error)?;
    let declared_alignment =
        serde_json::to_value(DeclaredAlignmentJson::from_alignment(declared_alignment))
            .map_err(json_sink_error)?;
    let input = serde_json::json!({
        "fragment_format_version": 1,
        "declared_alignment": declared_alignment,
        "report": {
            "selection": selection,
            "frequency": frequency,
            "health_policy": health_policy,
        }
    });
    let mut canonical = String::new();
    canonical_json(&input, &mut canonical)?;
    let digest: [u8; 32] = Sha256::digest(canonical.as_bytes()).into();
    Ok(hex_lower(&digest))
}

fn arrow_sink_error(
    operation: &'static str,
) -> impl FnOnce(arrow::error::ArrowError) -> FleetError {
    move |err| FleetError::FleetSink {
        operation,
        source: Box::new(err),
    }
}

fn io_sink_error(operation: &'static str) -> impl FnOnce(io::Error) -> FleetError {
    move |err| FleetError::FleetSink {
        operation,
        source: Box::new(err),
    }
}

/// Streams bytes from an Arrow IPC writer into SHA-256 and a byte count.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    fn into_parts(self) -> (W, [u8; 32], u64) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (self.inner, digest, self.bytes_written)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes_written = self.bytes_written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

type IpcWriter = FileWriter<BufWriter<HashingWriter<NamedTempFile>>>;

/// One in-progress Arrow IPC file: a temp file in the destination directory,
/// its streaming writer, and the row count the manifest reports.
struct IpcFile {
    file_name: &'static str,
    row_count: u64,
    writer: Option<IpcWriter>,
}

impl IpcFile {
    fn create(directory: &Path, file_name: &'static str, schema: &Schema) -> Result<Self> {
        let temp = NamedTempFile::new_in(directory)
            .map_err(io_sink_error("create fragment temporary file"))?;
        let writer = FileWriter::try_new_buffered(HashingWriter::new(temp), schema)
            .map_err(arrow_sink_error("write Arrow IPC schema"))?;
        Ok(Self {
            file_name,
            row_count: 0,
            writer: Some(writer),
        })
    }

    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        let writer = self.writer.as_mut().ok_or_else(|| FleetError::FleetSink {
            operation: "write Arrow IPC batch",
            source: Box::new(io::Error::other("the Arrow IPC file is already finished")),
        })?;
        writer
            .write(batch)
            .map_err(arrow_sink_error("write Arrow IPC batch"))?;
        self.row_count = self
            .row_count
            .saturating_add(u64::try_from(batch.num_rows()).unwrap_or(u64::MAX));
        Ok(())
    }

    fn accounted_bytes(&self) -> u64 {
        self.writer.as_ref().map_or(0, |writer| {
            u64::try_from(writer.get_ref().capacity()).unwrap_or(u64::MAX)
        })
    }

    fn finish_and_persist(mut self, directory: &Path) -> Result<ManifestFileJson> {
        let mut writer = self.writer.take().ok_or_else(|| FleetError::FleetSink {
            operation: "finish Arrow IPC file",
            source: Box::new(io::Error::other("the Arrow IPC file is already finished")),
        })?;
        writer
            .finish()
            .map_err(arrow_sink_error("finish Arrow IPC file"))?;
        let buffered = writer
            .into_inner()
            .map_err(arrow_sink_error("finish Arrow IPC file"))?;
        let mut hashing = buffered.into_inner().map_err(|err| FleetError::FleetSink {
            operation: "flush Arrow IPC file",
            source: Box::new(err.into_error()),
        })?;
        hashing
            .flush()
            .map_err(io_sink_error("flush Arrow IPC file"))?;
        let (temp, digest, byte_len) = hashing.into_parts();
        let final_path = directory.join(self.file_name);
        let persisted =
            temp.persist_noclobber(&final_path)
                .map_err(|err| FleetError::FleetSink {
                    operation: "persist Arrow IPC file",
                    source: Box::new(err.error),
                })?;
        drop(persisted);
        Ok(ManifestFileJson {
            path: self.file_name.to_string(),
            byte_len,
            row_count: self.row_count,
            sha256: hex_lower(&digest),
        })
    }
}

/// Removes an incomplete fragment directory on any handled error or drop
/// until the complete manifest has been written and the guard disarmed.
struct StagingDirGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Err(first_error) = fs::remove_dir_all(&self.path) else {
            return;
        };
        if first_error.kind() == io::ErrorKind::NotFound {
            return;
        }
        // A failed write may have left the staging directory read-only; the
        // directory is ours and incomplete, so restore write permission once
        // and retry its removal.
        if let Ok(metadata) = fs::metadata(&self.path) {
            let mut permissions = metadata.permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                permissions.set_mode(permissions.mode() | 0o700);
            }
            #[cfg(not(unix))]
            permissions.set_readonly(false);
            if fs::set_permissions(&self.path, permissions).is_ok()
                && fs::remove_dir_all(&self.path).is_ok()
            {
                return;
            }
        }
        tracing::warn!(
            path = %self.path.display(),
            error = %first_error,
            "could not remove an incomplete fleet fragment directory"
        );
    }
}

pub(super) fn homes_schema() -> Schema {
    Schema::new(vec![
        Field::new("home_index", DataType::UInt64, false),
        Field::new("bldg_id", DataType::Int64, false),
        Field::new("weight", DataType::Float64, false),
        Field::new("status", DataType::Utf8, false),
        Field::new("reason", DataType::Utf8, true),
        Field::new("steps", DataType::Int64, false),
        Field::new("entered_fold", DataType::Boolean, false),
        Field::new("has_metrics", DataType::Boolean, false),
        Field::new("total_energy_kwh", DataType::Float64, true),
        Field::new("peak_power_kw", DataType::Float64, true),
        Field::new("has_health", DataType::Boolean, false),
        Field::new("health_port_rollbacks", DataType::Int64, true),
        Field::new("health_rejected_control_signals", DataType::Int64, true),
        Field::new("health_clamped_actions", DataType::Int64, true),
        Field::new("health_curve_index_clamps", DataType::Int64, true),
        Field::new("health_fluid_payload_absences", DataType::Int64, true),
        Field::new("health_evicted_actors", DataType::Int64, true),
        Field::new("health_cross_tier_deadband_events", DataType::Int64, true),
        Field::new(
            "health_ideal_capacity_unsolved_steps",
            DataType::Int64,
            true,
        ),
        Field::new("health_discarded_state_energy_wh", DataType::Float64, true),
    ])
}

fn metadata_struct_fields() -> Fields {
    Fields::from(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("value", DataType::Utf8, false),
    ])
}

fn metadata_list_field() -> Field {
    let struct_type = DataType::Struct(metadata_struct_fields());
    Field::new(
        "metadata",
        DataType::List(Arc::new(Field::new("item", struct_type, true))),
        false,
    )
}

pub(super) fn fields_schema() -> Schema {
    Schema::new(vec![
        Field::new("home_index", DataType::UInt64, false),
        Field::new("field_index", DataType::UInt32, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("nullable", DataType::Boolean, false),
        metadata_list_field(),
    ])
}

pub(super) fn periods_schema() -> Schema {
    Schema::new(vec![
        Field::new("home_index", DataType::UInt64, false),
        Field::new("period_key_s", DataType::Int64, false),
    ])
}

pub(super) fn values_schema() -> Schema {
    Schema::new(vec![
        Field::new("home_index", DataType::UInt64, false),
        Field::new("period_key_s", DataType::Int64, false),
        Field::new("field_index", DataType::UInt32, false),
        Field::new("value", DataType::Float64, true),
    ])
}

fn home_batch(home: &FleetHomeRecord<'_>) -> Result<RecordBatch> {
    let home_index = u64::try_from(home.home_index).map_err(|_| FleetError::FleetSink {
        operation: "encode home_index",
        source: Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "home_index does not fit in UInt64",
        )),
    })?;
    let mut home_indices = UInt64Builder::new();
    let mut bldg_ids = Int64Builder::new();
    let mut weights = Float64Builder::new();
    let mut statuses = StringBuilder::new();
    let mut reasons = StringBuilder::new();
    let mut steps = Int64Builder::new();
    let mut entered_fold = BooleanBuilder::new();
    let mut has_metrics = BooleanBuilder::new();
    let mut total_energy = Float64Builder::new();
    let mut peak_power = Float64Builder::new();
    let mut has_health = BooleanBuilder::new();
    let mut health_counters = [
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
        Int64Builder::new(),
    ];
    let mut health_discarded = Float64Builder::new();

    home_indices.append_value(home_index);
    bldg_ids.append_value(home.bldg_id);
    weights.append_value(home.weight);
    statuses.append_value(match home.status {
        HomeStatus::Ok => "ok",
        HomeStatus::Degraded(_) => "degraded",
        HomeStatus::Failed(_) => "failed",
    });
    match home.reason() {
        Some(reason) => reasons.append_value(reason),
        None => reasons.append_null(),
    }
    steps.append_value(i64::try_from(home.steps).unwrap_or(i64::MAX));
    entered_fold.append_value(home.entered_fold);
    has_metrics.append_value(home.metrics.is_some());
    match home.metrics {
        Some(metrics) => {
            total_energy.append_value(metrics.total_energy_kwh.net_energy_kwh);
            peak_power.append_value(metrics.grid_interaction_metrics.peak_import_kw);
        }
        None => {
            total_energy.append_null();
            peak_power.append_null();
        }
    }
    has_health.append_value(home.health.is_some());
    match home.health {
        Some(health) => {
            let counters = [
                health.port_rollbacks,
                health.rejected_control_signals,
                health.clamped_actions,
                health.curve_index_clamps,
                health.fluid_payload_absences,
                health.evicted_actors,
                health.cross_tier_deadband_events,
                health.ideal_capacity_unsolved_steps,
            ];
            for (builder, count) in health_counters.iter_mut().zip(counters) {
                builder.append_value(i64::try_from(count).unwrap_or(i64::MAX));
            }
            health_discarded.append_value(health.discarded_state_energy_wh);
        }
        None => {
            for builder in &mut health_counters {
                builder.append_null();
            }
            health_discarded.append_null();
        }
    }
    let schema = homes_schema();
    let arrays: Vec<ArrayRef> = vec![
        Arc::new(home_indices.finish()),
        Arc::new(bldg_ids.finish()),
        Arc::new(weights.finish()),
        Arc::new(statuses.finish()),
        Arc::new(reasons.finish()),
        Arc::new(steps.finish()),
        Arc::new(entered_fold.finish()),
        Arc::new(has_metrics.finish()),
        Arc::new(total_energy.finish()),
        Arc::new(peak_power.finish()),
        Arc::new(has_health.finish()),
        Arc::new(health_counters[0].finish()),
        Arc::new(health_counters[1].finish()),
        Arc::new(health_counters[2].finish()),
        Arc::new(health_counters[3].finish()),
        Arc::new(health_counters[4].finish()),
        Arc::new(health_counters[5].finish()),
        Arc::new(health_counters[6].finish()),
        Arc::new(health_counters[7].finish()),
        Arc::new(health_discarded.finish()),
    ];
    RecordBatch::try_new(Arc::new(schema), arrays).map_err(|err| FleetError::FleetSink {
        operation: "build homes Arrow batch",
        source: Box::new(err),
    })
}

fn fields_batch(home_index: usize, fields: &[Field]) -> Result<Option<RecordBatch>> {
    if fields.is_empty() {
        return Ok(None);
    }
    let home_index = u64::try_from(home_index).map_err(|_| FleetError::FleetSink {
        operation: "encode home_index",
        source: Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "home_index does not fit in UInt64",
        )),
    })?;
    let mut home_indices = UInt64Builder::new();
    let mut field_indices = UInt32Builder::new();
    let mut names = StringBuilder::new();
    let mut nullables = BooleanBuilder::new();
    let mut metadata_lists = ListBuilder::new(StructBuilder::new(
        metadata_struct_fields(),
        vec![
            Box::new(StringBuilder::new()),
            Box::new(StringBuilder::new()),
        ],
    ));

    for (field_index, field) in fields.iter().enumerate() {
        let field_index = u32::try_from(field_index).map_err(|_| FleetError::FleetSink {
            operation: "encode field_index",
            source: Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "field_index does not fit in UInt32",
            )),
        })?;
        home_indices.append_value(home_index);
        field_indices.append_value(field_index);
        names.append_value(field.name());
        nullables.append_value(field.is_nullable());
        let mut metadata: Vec<(&String, &String)> = field.metadata().iter().collect();
        metadata.sort_by_key(|(left, _)| *left);
        let struct_builder = metadata_lists.values();
        for (key, value) in metadata {
            struct_builder
                .field_builder::<StringBuilder>(0)
                .expect("the metadata key builder is a StringBuilder")
                .append_value(key);
            struct_builder
                .field_builder::<StringBuilder>(1)
                .expect("the metadata value builder is a StringBuilder")
                .append_value(value);
            struct_builder.append(true);
        }
        metadata_lists.append(true);
    }
    let schema = Arc::new(fields_schema());
    let arrays: Vec<ArrayRef> = vec![
        Arc::new(home_indices.finish()),
        Arc::new(field_indices.finish()),
        Arc::new(names.finish()),
        Arc::new(nullables.finish()),
        Arc::new(metadata_lists.finish()),
    ];
    RecordBatch::try_new(schema, arrays)
        .map(Some)
        .map_err(|err| FleetError::FleetSink {
            operation: "build fields Arrow batch",
            source: Box::new(err),
        })
}

fn periods_batch(
    home_index: usize,
    table: &BTreeMap<i64, Vec<Option<f64>>>,
) -> Result<Option<RecordBatch>> {
    if table.is_empty() {
        return Ok(None);
    }
    let home_index = u64::try_from(home_index).map_err(|_| FleetError::FleetSink {
        operation: "encode home_index",
        source: Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "home_index does not fit in UInt64",
        )),
    })?;
    let mut home_indices = UInt64Builder::new();
    let mut period_keys = Int64Builder::new();
    for &period_key in table.keys() {
        home_indices.append_value(home_index);
        period_keys.append_value(period_key);
    }
    let arrays: Vec<ArrayRef> = vec![
        Arc::new(home_indices.finish()),
        Arc::new(period_keys.finish()),
    ];
    RecordBatch::try_new(Arc::new(periods_schema()), arrays)
        .map(Some)
        .map_err(|err| FleetError::FleetSink {
            operation: "build periods Arrow batch",
            source: Box::new(err),
        })
}

fn values_batch(
    home_index: usize,
    table: &BTreeMap<i64, Vec<Option<f64>>>,
) -> Result<Option<RecordBatch>> {
    if table.is_empty() || table.values().all(Vec::is_empty) {
        return Ok(None);
    }
    let home_index = u64::try_from(home_index).map_err(|_| FleetError::FleetSink {
        operation: "encode home_index",
        source: Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "home_index does not fit in UInt64",
        )),
    })?;
    let mut home_indices = UInt64Builder::new();
    let mut period_keys = Int64Builder::new();
    let mut field_indices = UInt32Builder::new();
    let mut values = Float64Builder::new();
    for (&period_key, row) in table {
        for (field_index, value) in row.iter().enumerate() {
            let field_index = u32::try_from(field_index).map_err(|_| FleetError::FleetSink {
                operation: "encode field_index",
                source: Box::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "field_index does not fit in UInt32",
                )),
            })?;
            home_indices.append_value(home_index);
            period_keys.append_value(period_key);
            field_indices.append_value(field_index);
            values.append_option(*value);
        }
    }
    let arrays: Vec<ArrayRef> = vec![
        Arc::new(home_indices.finish()),
        Arc::new(period_keys.finish()),
        Arc::new(field_indices.finish()),
        Arc::new(values.finish()),
    ];
    RecordBatch::try_new(Arc::new(values_schema()), arrays)
        .map(Some)
        .map_err(|err| FleetError::FleetSink {
            operation: "build values Arrow batch",
            source: Box::new(err),
        })
}

/// The canonical Arrow IPC fragment writer: streams each home's rows into
/// six uncompressed Arrow IPC files in a newly created directory, then writes
/// `manifest.json` last and disarms the staging cleanup guard.
pub(crate) struct ArrowIpcFleetSink {
    directory: PathBuf,
    shard: Option<FleetShardSpec>,
    homes: Option<IpcFile>,
    fields: Option<IpcFile>,
    periods: Option<IpcFile>,
    values: Option<IpcFile>,
    aggregate: Option<IpcFile>,
    covered_weight: Option<IpcFile>,
    manifest: Option<FragmentManifestMetadata>,
    schema_digest: Option<String>,
    guard: StagingDirGuard,
}

impl ArrowIpcFleetSink {
    /// Creates a new fragment directory and opens the four per-home Arrow
    /// IPC writers. Fails closed when `directory` already exists. On any
    /// handled error or drop before `finish` completes, the incomplete
    /// directory and its temporary files are removed.
    ///
    /// # Errors
    ///
    /// [`FleetError::FleetSink`] when the directory cannot be created or a
    /// temporary Arrow IPC file cannot be opened.
    pub(crate) fn create(
        directory: impl Into<PathBuf>,
        shard: Option<FleetShardSpec>,
    ) -> Result<Self> {
        let directory = directory.into();
        fs::create_dir(&directory).map_err(io_sink_error("create fragment directory"))?;
        let guard = StagingDirGuard::new(directory.clone());
        let homes = IpcFile::create(&directory, "homes.arrow", &homes_schema())?;
        let fields = IpcFile::create(&directory, "fields.arrow", &fields_schema())?;
        let periods = IpcFile::create(&directory, "periods.arrow", &periods_schema())?;
        let values = IpcFile::create(&directory, "values.arrow", &values_schema())?;
        Ok(Self {
            directory,
            shard,
            homes: Some(homes),
            fields: Some(fields),
            periods: Some(periods),
            values: Some(values),
            aggregate: None,
            covered_weight: None,
            manifest: None,
            schema_digest: None,
            guard,
        })
    }

    /// Supplies the run metadata the manifest records. Called by
    /// `simulate_to_fragment` after the fold finishes and before `finish`.
    pub(super) fn configure_manifest(&mut self, metadata: FragmentManifestMetadata) -> Result<()> {
        if let Some(spec) = &self.shard
            && (metadata.shard_index != spec.shard_index()
                || metadata.shard_count != spec.shard_count()
                || metadata.first_home != spec.home_range().start
                || metadata.home_count != spec.home_range().len())
        {
            return Err(FleetError::InvalidShardPlan {
                message: format!(
                    "the fragment manifest's shard slice does not match shard {} ({:?})",
                    spec.shard_index(),
                    spec.home_range()
                ),
            });
        }
        let digest = schema_digest(&metadata.report, metadata.declared_alignment)?;
        self.manifest = Some(metadata);
        self.schema_digest = Some(digest);
        Ok(())
    }

    fn finish_arrow_file(
        slot: &mut Option<IpcFile>,
        directory: &Path,
        label: &'static str,
    ) -> Result<ManifestFileJson> {
        let file = slot.take().ok_or_else(|| FleetError::FleetSink {
            operation: "finish fragment",
            source: Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} was not written"),
            )),
        })?;
        file.finish_and_persist(directory)
    }

    fn write_manifest(&self, manifest: &ManifestJson) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(manifest).map_err(json_sink_error)?;
        let path = self.directory.join("manifest.json");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io_sink_error("create manifest.json"))?;
        file.write_all(&bytes)
            .map_err(io_sink_error("write manifest.json"))?;
        file.flush().map_err(io_sink_error("flush manifest.json"))?;
        Ok(())
    }
}

impl FleetResultSink for ArrowIpcFleetSink {
    fn on_home(&mut self, home: FleetHomeRecord<'_>) -> Result<()> {
        let home_batch = home_batch(&home)?;
        self.homes
            .as_mut()
            .ok_or_else(|| FleetError::FleetSink {
                operation: "write homes Arrow batch",
                source: Box::new(io::Error::other("the homes writer is finished")),
            })?
            .write_batch(&home_batch)?;
        if let Some(batch) = fields_batch(home.home_index, home.fields)? {
            self.fields
                .as_mut()
                .expect("the fields writer is open")
                .write_batch(&batch)?;
        }
        if let Some(batch) = periods_batch(home.home_index, home.table)? {
            self.periods
                .as_mut()
                .expect("the periods writer is open")
                .write_batch(&batch)?;
        }
        if let Some(batch) = values_batch(home.home_index, home.table)? {
            self.values
                .as_mut()
                .expect("the values writer is open")
                .write_batch(&batch)?;
        }
        Ok(())
    }

    fn on_aggregate(
        &mut self,
        aggregate: &RecordBatch,
        covered_weight: &RecordBatch,
    ) -> Result<()> {
        if self.aggregate.is_some() || self.covered_weight.is_some() {
            return Err(FleetError::FleetSink {
                operation: "write aggregate Arrow tables",
                source: Box::new(io::Error::other(
                    "the aggregate tables were already delivered",
                )),
            });
        }
        let mut aggregate_file =
            IpcFile::create(&self.directory, "aggregate.arrow", aggregate.schema_ref())?;
        aggregate_file.write_batch(aggregate)?;
        let mut covered_weight_file = IpcFile::create(
            &self.directory,
            "covered_weight.arrow",
            covered_weight.schema_ref(),
        )?;
        covered_weight_file.write_batch(covered_weight)?;
        self.aggregate = Some(aggregate_file);
        self.covered_weight = Some(covered_weight_file);
        Ok(())
    }

    fn accounted_bytes(&self) -> u64 {
        [
            &self.homes,
            &self.fields,
            &self.periods,
            &self.values,
            &self.aggregate,
            &self.covered_weight,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .fold(0u64, |total, file| {
            total.saturating_add(file.accounted_bytes())
        })
    }

    fn finish(&mut self) -> Result<()> {
        let metadata = self.manifest.clone().ok_or_else(|| FleetError::FleetSink {
            operation: "write manifest.json",
            source: Box::new(io::Error::other(
                "the fragment manifest metadata was not configured",
            )),
        })?;
        let digest = self
            .schema_digest
            .clone()
            .ok_or_else(|| FleetError::FleetSink {
                operation: "write manifest.json",
                source: Box::new(io::Error::other(
                    "the fragment schema digest was not configured",
                )),
            })?;
        let directory = self.directory.clone();
        let mut files = vec![
            Self::finish_arrow_file(&mut self.aggregate, &directory, "aggregate.arrow")?,
            Self::finish_arrow_file(&mut self.covered_weight, &directory, "covered_weight.arrow")?,
            Self::finish_arrow_file(&mut self.fields, &directory, "fields.arrow")?,
            Self::finish_arrow_file(&mut self.homes, &directory, "homes.arrow")?,
            Self::finish_arrow_file(&mut self.periods, &directory, "periods.arrow")?,
            Self::finish_arrow_file(&mut self.values, &directory, "values.arrow")?,
        ];
        files.sort_by(|left, right| left.path.cmp(&right.path));
        let manifest = ManifestJson {
            format_version: 1,
            shard_index: metadata.shard_index,
            shard_count: metadata.shard_count,
            first_home: metadata.first_home,
            home_count: metadata.home_count,
            chunk_size: metadata.chunk_size,
            report_frequency: serde_json::to_value(metadata.report.frequency)
                .map_err(json_sink_error)?,
            declared_alignment: DeclaredAlignmentJson::from_alignment(metadata.declared_alignment),
            fold_rows: FoldRowsJson::from_rows(metadata.fold_rows),
            time_grid: metadata.time_grid.as_ref().map(TimeGridJson::from_spec),
            resolved_offsets_s: metadata.resolved_offsets_s.clone(),
            selection_matched_names: metadata.selection_matched_names.clone(),
            selection_pattern_matched: metadata.selection_pattern_matched,
            schema_digest: digest,
            files,
            complete: true,
        };
        self.write_manifest(&manifest)?;
        self.guard.disarm();
        Ok(())
    }
}
