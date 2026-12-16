//! Streaming output writer (Parquet / CSV) and the in-memory destination.
//!
//! One recorder per report. A `Memory` destination retains every flushed
//! batch; a `Parquet` or `Csv` destination streams rows to a partial file
//! created lazily at the first batch and published at close. Rows are
//! buffered up to `chunk_size` and flushed incrementally, keeping peak
//! memory proportional to `chunk_size` rather than simulation length.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::builder::NullBufferBuilder;
use arrow::array::{Array, Float64Array, RecordBatch, TimestampMillisecondArray};
use arrow::buffer::ScalarBuffer;
use arrow::datatypes::Schema;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::callback::CallbackAttachment;
use hares_input::Destination;
use tracing;

use super::OutputSummary;

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("arrow error: {0}")]
    Arrow(#[from] arrow::error::ArrowError),
    #[error("parquet error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("I/O error at {path}: {source}")]
    PathIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("row has {got} values but schema has {expected} columns")]
    ColumnMismatch { expected: usize, got: usize },
    /// A row's packed validity bitmap does not cover the schema's value
    /// columns: `expected` is the word count the columns need, `got` the
    /// words the caller supplied.
    #[error("row validity bitmap has {got} words, expected {expected}")]
    ValidityBitmapMismatch { expected: usize, got: usize },
    #[error("chunk_size must be > 0")]
    InvalidChunkSize,
    #[error(
        "cannot publish {target}: the target exists and the report does not \
         overwrite it; set overwrite: true to replace it"
    )]
    TargetExists { target: PathBuf },
    #[error(
        "cannot publish {target}: this filesystem provides no hard links, and \
         a report that does not overwrite publishes by hard link; set \
         overwrite: true to publish by rename"
    )]
    HardLinkUnavailable { target: PathBuf },
    #[error("callback for report '{report}' failed: {message}")]
    Callback { report: String, message: String },
    /// A rows snapshot did not fit the recorder it restores into: the
    /// values' width does not match the schema, the buffered tail exceeds
    /// the rows, or the batch count disagrees with the flushed shape.
    #[error("report rows snapshot: {0}")]
    Snapshot(String),
    /// A non-memory recorder that already recorded rows, opened a backend, or
    /// closed/published cannot be reset for a rerun.
    #[error(
        "cannot reset {destination} for rerun: the recorder has already started or published \
         output; build a fresh dwelling or use a memory report to rerun"
    )]
    CannotReset { destination: String },
}

/// Whether a `hard_link` failure means this filesystem cannot complete a
/// hard link, as opposed to an ordinary path failure: the capability
/// errors are `Unsupported` and `CrossesDevices`. `PermissionDenied`
/// (EPERM, a filesystem that refuses links without declaring them
/// unsupported) and every other kind is a path error.
fn hard_link_unavailable(source: &std::io::Error) -> bool {
    matches!(
        source.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::CrossesDevices
    )
}

/// Inner writer abstraction over Parquet and CSV backends.
enum Backend {
    Parquet(Box<ArrowWriter<BufWriter<File>>>),
    Csv(Box<arrow::csv::Writer<BufWriter<File>>>),
}

/// The per-recorder partial-name counter: two recorders in one process
/// never share a partial file. The pid and the creation nanos in the name
/// do the cross-process part: a pid is only unique among concurrently
/// running processes, so a reused pid must not reconstruct a stale
/// partial name.
static PARTIAL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A recorder's row stream, as a checkpoint section: every row's
/// timestamp and values in row order, the trailing rows that were still
/// buffered when the checkpoint was taken, the batch count (the
/// batch index a resumed run's callback deliveries continue from) and
/// the chunk size the writing run's recorder flushed at.
///
/// The rows carry the recorder's whole output state: a fresh recorder
/// restored from the snapshot holds the written run's batches bitwise,
/// the batches rebuilt from the rows deterministically (the flushes ran
/// at the chunk boundaries, so the batch boundaries follow from the row
/// stream and the chunk size, which is why the chunk size travels with
/// the rows: a recorder built at another chunk size would rebuild the
/// same rows into batches of different shapes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportRowsSnapshot {
    /// Every row's timestamps, in row order (the naive local wall-clock
    /// milliseconds the Time field carries).
    pub timestamps: Vec<i64>,
    /// Every row's values, row-major: `timestamps.len()` rows of one
    /// entry per value column, in the schema's order.
    pub values: Vec<f64>,
    /// Every row's per-column validity, row-major in the same shape as
    /// `values`: a false entry is a null cell. The null cells the engine
    /// writes (a not-applicable value is null, never a substituted 0.0)
    /// survive the checkpoint bit for bit.
    #[serde(default)]
    pub valid: Vec<bool>,
    /// The trailing rows that were still buffered (not yet flushed) when
    /// the checkpoint was taken.
    pub buffered_rows: usize,
    /// Batches the recorder had built (and delivered) so far.
    pub batches_built: u64,
    /// The chunk size the writing run's recorder flushed at. The restore
    /// refuses a recorder built at another: its flush boundaries would
    /// re-chunk the rows into batches the writing run never built.
    pub chunk_size: usize,
}

impl ReportRowsSnapshot {
    /// The batch count the rows rebuild at `chunk_size` (the flushed
    /// prefix, divided at the chunk boundaries, the final batch short
    /// only when the rows end mid-chunk): the number a restore's
    /// batch-count gate expects `batches_built` to name. One formula for
    /// every checker, so the pre-mutation validators and the restore
    /// cannot drift apart.
    #[must_use]
    pub fn expected_batches(&self, chunk_size: usize) -> u64 {
        let flushed = self.timestamps.len().saturating_sub(self.buffered_rows);
        if flushed == 0 {
            0
        } else {
            u64::try_from(flushed.div_ceil(chunk_size)).expect("row count fits u64")
        }
    }
}

impl StreamingRecorder {
    /// The recorder's row stream as a checkpoint section; the counterpart
    /// of [`Self::restore_rows`].
    #[must_use]
    pub fn rows_snapshot(&self) -> ReportRowsSnapshot {
        let width = self.value_bufs.len();
        let buffered = self.timestamp_buf.len();
        let mut timestamps = Vec::with_capacity(self.total_rows);
        let mut values = Vec::with_capacity(self.total_rows * width);
        let mut valid = Vec::with_capacity(self.total_rows * width);
        // The flushed batches' rows first, in flush order: the batches'
        // schema is the recorder's own.
        for batch in &self.flushed_batches {
            let ts = batch
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("the recorder's batches carry the Time column");
            let columns: Vec<&Float64Array> = batch
                .columns()
                .iter()
                .skip(1)
                .map(|c| {
                    c.as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("the recorder's batches carry f64 value columns")
                })
                .collect();
            for r in 0..batch.num_rows() {
                timestamps.push(ts.value(r));
                for column in &columns {
                    valid.push(column.is_valid(r));
                    values.push(column.value(r));
                }
            }
        }
        // Then the buffered rows.
        for r in 0..buffered {
            timestamps.push(self.timestamp_buf[r]);
            for (buf, builder) in self.value_bufs.iter().zip(&self.null_builders) {
                valid.push(builder.is_valid(r));
                values.push(buf[r]);
            }
        }
        ReportRowsSnapshot {
            timestamps,
            values,
            valid,
            buffered_rows: buffered,
            batches_built: self.batches_built,
            chunk_size: self.chunk_size,
        }
    }

    /// Validates a row stream against this recorder without changing either
    /// side. The dwelling's checkpoint gate and the recorder's own restore
    /// share this check so every rejection happens before any state changes.
    ///
    /// # Errors
    ///
    /// [`OutputError::Snapshot`] when the section does not fit this
    /// recorder: a chunk size off this recorder's, a values or validity
    /// width off the schema's column count, a buffered tail beyond the rows
    /// or not smaller than the chunk size, a batch count that disagrees
    /// with the flushed shape, or a null in a non-nullable column.
    pub fn validate_rows(&self, snapshot: &ReportRowsSnapshot) -> Result<(), OutputError> {
        if !self.is_memory() {
            return Err(OutputError::Snapshot(
                "cannot restore rows into a non-memory recorder".to_string(),
            ));
        }
        if snapshot.chunk_size != self.chunk_size {
            return Err(OutputError::Snapshot(format!(
                "the report was written with chunk size {}, this run uses {}",
                snapshot.chunk_size, self.chunk_size
            )));
        }
        let width = self.value_bufs.len();
        let rows = snapshot.timestamps.len();
        if snapshot.values.len() != rows * width {
            return Err(OutputError::Snapshot(format!(
                "the rows carry {} values for {} rows of {} columns",
                snapshot.values.len(),
                rows,
                width
            )));
        }
        if snapshot.valid.len() != rows * width {
            return Err(OutputError::Snapshot(format!(
                "the rows carry {} validity entries for {} rows of {} columns",
                snapshot.valid.len(),
                rows,
                width
            )));
        }
        if snapshot.buffered_rows > rows {
            return Err(OutputError::Snapshot(format!(
                "the buffered tail ({}) exceeds the rows ({rows})",
                snapshot.buffered_rows
            )));
        }
        if snapshot.buffered_rows >= self.chunk_size {
            // A recorder flushes at the chunk boundary, so its buffered
            // tail is always smaller than the chunk size; a larger tail
            // would re-chunk the rows into batches the writing run never
            // built.
            return Err(OutputError::Snapshot(format!(
                "the buffered tail ({}) is not smaller than the chunk size ({})",
                snapshot.buffered_rows, self.chunk_size
            )));
        }
        let expected_batches = snapshot.expected_batches(self.chunk_size);
        if snapshot.batches_built != expected_batches {
            return Err(OutputError::Snapshot(format!(
                "the section names {} built batches but its rows rebuild {}",
                snapshot.batches_built, expected_batches
            )));
        }
        for (column, field) in self.schema.fields().iter().skip(1).enumerate() {
            if rows > 0
                && !field.is_nullable()
                && snapshot.valid[column..]
                    .iter()
                    .step_by(width)
                    .any(|&valid| !valid)
            {
                return Err(OutputError::Snapshot(format!(
                    "column '{}' is declared non-nullable but contains null values",
                    field.name()
                )));
            }
        }
        Ok(())
    }

    /// Restores the recorder's row stream from its checkpoint section:
    /// the flushed batches rebuild from the rows (the flushes ran at the
    /// chunk boundaries, the section's buffered tail marks the boundary),
    /// and the counters take the snapshot's. The attached callback, if
    /// any, sees none of the restored rows: the run that wrote the
    /// checkpoint delivered them from its own recorder; the restored
    /// counters keep the resumed run's deliveries continuing the
    /// original's index.
    ///
    /// # Errors
    ///
    /// [`OutputError::Snapshot`] when [`Self::validate_rows`] rejects the
    /// section. Validation finishes before any recorder state changes.
    pub fn restore_rows(&mut self, snapshot: &ReportRowsSnapshot) -> Result<(), OutputError> {
        self.validate_rows(snapshot)?;
        let width = self.value_bufs.len();
        let rows = snapshot.timestamps.len();
        let flushed = rows - snapshot.buffered_rows;

        let row_at = |r: usize| -> (i64, &[f64], &[bool]) {
            (
                snapshot.timestamps[r],
                &snapshot.values[r * width..(r + 1) * width],
                &snapshot.valid[r * width..(r + 1) * width],
            )
        };

        // The flushed prefix rebuilds as batches of the chunk size, the
        // final one possibly short when the written run closed its output
        // before the checkpoint.
        self.flushed_batches.clear();
        let mut start = 0;
        while start < flushed {
            let end = (start + self.chunk_size).min(flushed);
            let mut columns: Vec<Arc<dyn arrow::array::Array>> = Vec::with_capacity(width + 1);
            columns.push(Arc::new(TimestampMillisecondArray::from(
                snapshot.timestamps[start..end].to_vec(),
            )));
            for c in 0..width {
                let column: Vec<Option<f64>> = (start..end)
                    .map(|r| {
                        snapshot.valid[r * width + c].then_some(snapshot.values[r * width + c])
                    })
                    .collect();
                columns.push(Arc::new(Float64Array::from(column)));
            }
            let batch = RecordBatch::try_new(Arc::clone(&self.schema), columns)?;
            self.flushed_batches.push(batch);
            start = end;
        }

        // The buffered tail lands back in the buffers: a fresh null
        // builder per column (never a truncate, which would keep the
        // writing run's materialised bitmap) and the shared append
        // helper, so a restored all-valid chunk allocates no bitmap.
        self.timestamp_buf = Vec::with_capacity(self.chunk_size);
        for buf in &mut self.value_bufs {
            *buf = Vec::with_capacity(self.chunk_size);
        }
        for builder in &mut self.null_builders {
            *builder = NullBufferBuilder::new(self.chunk_size);
        }
        self.total_rows = flushed;
        for r in flushed..rows {
            let (timestamp, values, valid) = row_at(r);
            self.append_row(timestamp, values, RowValidity::Slice(valid))?;
        }
        self.batches_built = snapshot.batches_built;
        self.reopen_memory();
        Ok(())
    }

    /// Builds a validated replacement recorder from a checkpoint row
    /// stream, leaving this recorder untouched. The replacement is a fresh
    /// memory recorder at this recorder's schema and chunk size, carrying
    /// this recorder's attached callback; the row stream restores into it
    /// only after the section is accepted, so a refused restore discards
    /// the replacement and this recorder is unchanged. The counterpart of
    /// [`Self::restore_rows`] for a two-phase restore that stages the
    /// replacement before committing it.
    ///
    /// # Errors
    ///
    /// [`OutputError::Snapshot`] when the section does not fit this
    /// recorder (including a non-memory destination, which a checkpoint
    /// cannot resume), and [`OutputError::InvalidChunkSize`] if this
    /// recorder's chunk size is zero (it cannot be: `new` rejects zero).
    pub fn restored(&self, snapshot: &ReportRowsSnapshot) -> Result<Self, OutputError> {
        self.validate_rows(snapshot)?;
        let mut replacement =
            Self::new((*self.schema).clone(), self.chunk_size, Destination::Memory)?;
        replacement.restore_rows(snapshot)?;
        replacement.callback = self.callback.clone();
        Ok(replacement)
    }

    /// Validates whether this recorder can be reset for a fresh rerun without
    /// changing any recorder state.
    ///
    /// A `Memory` recorder can always be reset. A file-backed (`Parquet`/`Csv`)
    /// or `Callback` recorder is accepted only while still unused (unclosed,
    /// unpublished, zero rows recorded, and no open backend); once started or
    /// closed, resetting it would discard streamed output or reopen a published
    /// destination.
    ///
    /// # Errors
    ///
    /// [`OutputError::CannotReset`] when a non-memory recorder has already
    /// recorded rows, opened a backend, closed, or published.
    pub fn validate_reset_for_rerun(&self) -> Result<(), OutputError> {
        if !self.is_memory()
            && (self.closed || self.published || self.total_rows > 0 || self.backend.is_some())
        {
            return Err(OutputError::CannotReset {
                destination: match &self.destination {
                    Destination::Parquet { path, .. } | Destination::Csv { path, .. } => {
                        format!("file '{}'", path.display())
                    }
                    Destination::Callback => "callback destination".to_string(),
                    Destination::Memory => unreachable!("checked !self.is_memory() above"),
                },
            });
        }
        Ok(())
    }

    /// Resets a recorder for a fresh rerun, clearing retained batches and
    /// buffered rows and reopening a closed `Memory` recorder with buffers
    /// pre-sized to `chunk_size`.
    ///
    /// An already-unused recorder (including a fresh file or callback recorder
    /// before any rows are recorded) is left untouched.
    ///
    /// # Errors
    ///
    /// [`OutputError::CannotReset`] when [`Self::validate_reset_for_rerun`]
    /// refuses the reset. Validation finishes before any state changes.
    pub fn reset_for_rerun(&mut self) -> Result<(), OutputError> {
        self.validate_reset_for_rerun()?;
        if !self.is_memory() {
            return Ok(());
        }
        if self.total_rows == 0
            && self.flushed_batches.is_empty()
            && !self.closed
            && !self.published
            && self.timestamp_buf.is_empty()
        {
            return Ok(());
        }
        self.flushed_batches.clear();
        self.timestamp_buf = Vec::with_capacity(self.chunk_size);
        for buf in &mut self.value_bufs {
            *buf = Vec::with_capacity(self.chunk_size);
        }
        for builder in &mut self.null_builders {
            *builder = NullBufferBuilder::new(self.chunk_size);
        }
        self.total_rows = 0;
        self.batches_built = 0;
        self.reopen_memory();
        Ok(())
    }

    /// Reopens a `Memory` recorder after close so subsequent pushes flush into
    /// batches again. Callers must enforce `self.is_memory()` first.
    fn reopen_memory(&mut self) {
        debug_assert!(self.is_memory(), "only Memory recorders can be reopened");
        self.closed = false;
        self.published = false;
    }
}

/// One report's streaming recorder: buffers rows, flushes batches to the
/// report's destination.
///
/// A `Memory` destination retains every flushed batch (the report's frame).
/// A `Parquet` or `Csv` destination creates its file lazily at the first
/// batch, under a unique partial name in the target's directory, and
/// publishes it at close: by hard link (which never replaces an existing
/// file) with `overwrite: false`, by rename with `overwrite: true`. A run
/// that produces zero rows creates no file. `flush_and_close` publishes;
/// on a failed run the partial file is removed with
/// [`StreamingRecorder::discard_partial`].
pub struct StreamingRecorder {
    schema: Arc<Schema>,
    chunk_size: usize,
    timestamp_buf: Vec<i64>,
    value_bufs: Vec<Vec<f64>>,
    /// Per-column null bitmap, parallel to `value_bufs`: a null bit marks
    /// the rows' not-applicable cells (a not-applicable value is null,
    /// never a substituted 0.0), flushed into the batches' validity
    /// bitmaps. An all-valid column's builder allocates no bitmap at all.
    null_builders: Vec<NullBufferBuilder>,
    /// The report's destination: the retention rule and, for a file, the
    /// publish target.
    destination: Destination,
    /// The unique partial file the rows stream to, decided at construction
    /// and created at the first batch. `None` for a `Memory` destination.
    partial_path: Option<PathBuf>,
    backend: Option<Backend>,
    total_rows: usize,
    flushed_batches: Vec<RecordBatch>,
    /// Whether the partial file has been published (or discarded): a second
    /// close is a no-op, not a second publish.
    published: bool,
    /// The attached batch callback, if any: every built batch is handed to
    /// it in flush order. `None` when nothing is attached, which costs one
    /// branch per flush and nothing else.
    callback: Option<CallbackAttachment>,
    /// Batches built so far, the `batch_index` every delivery carries.
    batches_built: u64,
    /// Whether the recorder's outputs are published (the final flush and
    /// close has run). After this, rows pushed post-close remain buffered and
    /// no further batches are built, written to file, or delivered to the
    /// callback until `restore_rows` or `reset_for_rerun` reopens a `Memory`
    /// recorder.
    closed: bool,
}

impl StreamingRecorder {
    /// Create a new streaming recorder for one report's destination.
    ///
    /// # Arguments
    /// - `schema` -- Arrow schema defining the report's output columns.
    /// - `chunk_size` -- Maximum rows to buffer before flushing. Must be > 0.
    /// - `destination` -- Where the report's batches go.
    ///
    /// # Errors
    ///
    /// [`OutputError::InvalidChunkSize`] for a zero chunk size; for a file
    /// destination, the freeze-time checks run here, before the first step:
    /// [`OutputError::TargetExists`] when the target exists and the report
    /// does not overwrite it, and [`OutputError::PathIo`] when the target's
    /// parent directory is missing. The file itself is not created until
    /// the first batch.
    pub fn new(
        schema: Schema,
        chunk_size: usize,
        destination: Destination,
    ) -> Result<Self, OutputError> {
        if chunk_size == 0 {
            return Err(OutputError::InvalidChunkSize);
        }

        let schema = Arc::new(schema);
        // Number of f64 value columns (everything except the timestamp).
        let n_value_cols = schema.fields().len() - 1;

        let partial_path = match &destination {
            Destination::Memory | Destination::Callback => None,
            Destination::Parquet { path, overwrite } | Destination::Csv { path, overwrite } => {
                let parent = path.parent().unwrap_or_else(|| Path::new("."));
                match std::fs::metadata(parent) {
                    Ok(meta) if meta.is_dir() => {}
                    _ => {
                        return Err(OutputError::PathIo {
                            path: path.clone(),
                            source: std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "the destination's parent directory does not exist",
                            ),
                        });
                    }
                }
                if path.exists() && !overwrite {
                    return Err(OutputError::TargetExists {
                        target: path.clone(),
                    });
                }
                // The unique partial name: a dot file in the target's own
                // directory, named after it. The pid namespaces concurrent
                // processes, and the creation nanos keep the name unique
                // across a pid's reuse; the process-global counter separates
                // recorders created within one process.
                let file_name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "output".to_string());
                let n = PARTIAL_COUNTER.fetch_add(1, Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                Some(parent.join(format!(
                    ".{file_name}.partial-{}-{}-{n}",
                    std::process::id(),
                    nanos
                )))
            }
        };

        Ok(Self {
            schema,
            chunk_size,
            timestamp_buf: Vec::with_capacity(chunk_size),
            value_bufs: (0..n_value_cols)
                .map(|_| Vec::with_capacity(chunk_size))
                .collect(),
            null_builders: (0..n_value_cols)
                .map(|_| NullBufferBuilder::new(chunk_size))
                .collect(),
            destination,
            partial_path,
            backend: None,
            total_rows: 0,
            flushed_batches: Vec::new(),
            published: false,
            callback: None,
            batches_built: 0,
            closed: false,
        })
    }

    /// Whether this recorder's destination is [`Destination::Memory`].
    #[must_use]
    pub fn is_memory(&self) -> bool {
        matches!(self.destination, Destination::Memory)
    }

    /// The report's destination.
    #[must_use]
    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    /// Whether a batch callback is attached: a `Callback` destination
    /// recorder without one has nowhere to deliver its batches, and the
    /// freeze refuses the run rather than dropping them.
    #[must_use]
    pub fn has_attachment(&self) -> bool {
        self.callback.is_some()
    }

    /// Attaches a batch callback: every built batch is handed to it in
    /// flush order, with the context naming the report, the building and
    /// the batch index. A later attach replaces the earlier one.
    pub fn attach_callback(&mut self, attachment: CallbackAttachment) {
        self.callback = Some(attachment);
    }

    /// Creates the partial file's backend writer at the first batch: the
    /// lazy creation the destinations model runs on.
    fn ensure_backend(&mut self) -> Result<(), OutputError> {
        if self.backend.is_some() || self.partial_path.is_none() || self.closed || self.published {
            return Ok(());
        }
        let Some(partial) = &self.partial_path else {
            return Ok(());
        };
        let file = File::create(partial).map_err(|source| OutputError::PathIo {
            path: partial.clone(),
            source,
        })?;
        let buf_writer = BufWriter::new(file);
        self.backend = Some(match self.destination {
            Destination::Parquet { .. } => {
                let props = WriterProperties::builder()
                    .set_compression(Compression::SNAPPY)
                    .build();
                let writer =
                    ArrowWriter::try_new(buf_writer, Arc::clone(&self.schema), Some(props))?;
                Backend::Parquet(Box::new(writer))
            }
            Destination::Csv { .. } => {
                let writer = arrow::csv::WriterBuilder::new()
                    .with_header(true)
                    .build(buf_writer);
                Backend::Csv(Box::new(writer))
            }
            Destination::Memory => unreachable!("a memory destination has no partial file"),
            Destination::Callback => unreachable!("a callback destination has no partial file"),
        });
        tracing::info!(
            path = %partial.display(),
            "created partial output file"
        );
        Ok(())
    }

    /// Flush the current buffer to the destination, draining it into a
    /// `RecordBatch`.
    ///
    /// `preallocate_next` pre-sizes the replacement buffers to the chunk
    /// size, so consecutive chunks allocate their buffers once per chunk
    /// instead of geometrically doubling; the final close passes `false`,
    /// since nothing follows it.
    fn flush_inner(&mut self, preallocate_next: bool) -> Result<(), OutputError> {
        if self.closed || self.timestamp_buf.is_empty() {
            return Ok(());
        }

        let batch = self.build_batch(preallocate_next)?;
        let batch_index = self.batches_built;
        self.batches_built += 1;

        self.ensure_backend()?;
        match self.backend.as_mut() {
            Some(Backend::Parquet(w)) => {
                w.write(&batch)?;
            }
            Some(Backend::Csv(writer)) => {
                writer.write(&batch)?;
            }
            None => {}
        }

        // The callback sees every built batch exactly once, in flush
        // order, until the outputs are published. Its error fails the
        // flush, naming the report; the batch itself is already written
        // to the destination file, but a failed delivery ends the flush
        // before the retention push, so the batch is not retained.
        if let Some(attachment) = &self.callback
            && !self.closed
        {
            attachment
                .deliver(&batch, batch_index)
                .map_err(|err| OutputError::Callback {
                    report: attachment.report().to_string(),
                    message: err.message,
                })?;
        }

        if self.is_memory() {
            self.flushed_batches.push(batch);
        }

        Ok(())
    }

    /// Close the current backend writer, closing the file.
    fn close_backend_inner(&mut self) -> Result<(), OutputError> {
        if let Some(backend) = self.backend.take() {
            match backend {
                Backend::Parquet(w) => {
                    w.close()?;
                }
                Backend::Csv(writer) => {
                    use std::io::Write;
                    let mut buf_writer = writer.into_inner();
                    buf_writer.flush()?;
                }
            }
        }
        Ok(())
    }

    /// Publishes the partial file at the report's target path: by hard link
    /// plus partial removal with `overwrite: false` (the no-clobber form of
    /// the rename: the final name appears atomically and complete, and
    /// never replaces a file the caller asked to keep), by rename with
    /// `overwrite: true`. A zero-row run has no partial file and publishes
    /// nothing.
    fn publish(&mut self) -> Result<(), OutputError> {
        if self.published {
            return Ok(());
        }
        self.published = true;
        let Some(partial) = self.partial_path.clone() else {
            return Ok(());
        };
        if self.total_rows == 0 {
            // Zero rows: no file was ever created, nothing to publish.
            return Ok(());
        }
        let Some(target) = self.destination.path().cloned() else {
            return Ok(());
        };
        let overwrite = match self.destination {
            Destination::Parquet { overwrite, .. } | Destination::Csv { overwrite, .. } => {
                overwrite
            }
            Destination::Memory => unreachable!("a memory destination publishes nothing"),
            Destination::Callback => unreachable!("a callback destination publishes nothing"),
        };
        if overwrite {
            std::fs::rename(&partial, &target).map_err(|source| OutputError::PathIo {
                path: target.clone(),
                source,
            })?;
        } else {
            if let Err(source) = std::fs::hard_link(&partial, &target) {
                let _ = std::fs::remove_file(&partial);
                return Err(match source.kind() {
                    std::io::ErrorKind::AlreadyExists => OutputError::TargetExists {
                        target: target.clone(),
                    },
                    _ if hard_link_unavailable(&source) => OutputError::HardLinkUnavailable {
                        target: target.clone(),
                    },
                    _ => OutputError::PathIo {
                        path: target.clone(),
                        source,
                    },
                });
            }
            std::fs::remove_file(&partial).map_err(|source| OutputError::PathIo {
                path: partial.clone(),
                source,
            })?;
        }
        Ok(())
    }

    /// Removes the partial file: every failed run calls this for each of
    /// its recorders, so a failed run leaves no partial file.
    pub fn discard_partial(&mut self) {
        self.published = true;
        if let Some(partial) = &self.partial_path {
            let _ = std::fs::remove_file(partial);
        }
    }

    /// Append a single row. The `timestamp` is the row's naive local
    /// wall-clock milliseconds (the `Timestamp(Millisecond, None)` Time
    /// field's value; the schema metadata's `hares:utc_offset_s` recovers
    /// the instant); `values` contains the report's numeric columns in the
    /// report's schema order (excluding the timestamp column), and `valid`
    /// their validity in the same order: a false entry writes a null cell.
    ///
    /// Automatically flushes when the buffer reaches `chunk_size`.
    ///
    /// # Errors
    ///
    /// [`OutputError::ColumnMismatch`] when either slice is not one entry
    /// per value column.
    pub fn push_row(
        &mut self,
        timestamp: i64,
        values: &[f64],
        valid: &[bool],
    ) -> Result<(), OutputError> {
        self.append_row(timestamp, values, RowValidity::Slice(valid))?;
        self.flush_if_full()
    }

    /// Append a single row whose every column is valid: the identity
    /// projection's fast path, with no per-column validity slice to build
    /// and no null bitmap to materialize.
    ///
    /// Automatically flushes when the buffer reaches `chunk_size`.
    ///
    /// # Errors
    ///
    /// [`OutputError::ColumnMismatch`] when `values` is not one entry per
    /// value column.
    pub fn push_row_all_valid(
        &mut self,
        timestamp: i64,
        values: &[f64],
    ) -> Result<(), OutputError> {
        self.append_row(timestamp, values, RowValidity::AllValid)?;
        self.flush_if_full()
    }

    /// Append a single row whose validity is packed one bit per column:
    /// bit `c` of word `c / 64` set means column `c` is valid. The
    /// identity projection's hand-off when the union row carries nulls,
    /// consumed straight from [`crate::RowWriter::validity_words`].
    ///
    /// Automatically flushes when the buffer reaches `chunk_size`.
    ///
    /// # Errors
    ///
    /// [`OutputError::ColumnMismatch`] when `values` is not one entry per
    /// value column, and [`OutputError::ValidityBitmapMismatch`] when
    /// `words` is not the `u64` word count the columns need.
    pub fn push_row_bits(
        &mut self,
        timestamp: i64,
        values: &[f64],
        words: &[u64],
    ) -> Result<(), OutputError> {
        self.append_row(timestamp, values, RowValidity::Bits(words))?;
        self.flush_if_full()
    }

    /// Appends one row's values and validity to the buffers after
    /// validating every shape: the shared write path behind [`Self::push_row`],
    /// [`Self::push_row_all_valid`] and [`Self::push_row_bits`]. Validation
    /// runs before any mutation, so a rejected row leaves the recorder
    /// untouched. Does not flush.
    fn append_row(
        &mut self,
        timestamp: i64,
        values: &[f64],
        validity: RowValidity<'_>,
    ) -> Result<(), OutputError> {
        let expected = self.value_bufs.len();
        if values.len() != expected {
            return Err(OutputError::ColumnMismatch {
                expected,
                got: values.len(),
            });
        }
        validity.validate(expected)?;

        self.timestamp_buf.push(timestamp);
        for (column, (buf, builder)) in self
            .value_bufs
            .iter_mut()
            .zip(self.null_builders.iter_mut())
            .enumerate()
        {
            buf.push(values[column]);
            builder.append(validity.is_valid(column));
        }
        self.total_rows += 1;
        Ok(())
    }

    /// Flushes the buffer once it reaches the chunk size.
    fn flush_if_full(&mut self) -> Result<(), OutputError> {
        if self.timestamp_buf.len() >= self.chunk_size {
            self.flush_inner(true)?;
        }
        Ok(())
    }

    /// Flush the current buffer to the destination. No-op if buffer is empty.
    pub fn flush(&mut self) -> Result<(), OutputError> {
        self.flush_inner(true)
    }

    /// Flush remaining rows, close the backend file writer and publish the
    /// report's file.
    ///
    /// After this call, `push_row()` will still buffer but no further data
    /// will be written. `flushed_batches()` remains available. A second
    /// call is a no-op.
    pub fn flush_and_close(&mut self) -> Result<(), OutputError> {
        if self.closed {
            return Ok(());
        }
        // The final flush pre-sizes nothing: no chunk follows the close.
        self.flush_inner(false)?;
        self.close_backend_inner()?;
        self.publish()?;
        // The outputs are published: the final partial batch was delivered
        // by the flush above, and nothing reaches the callback after this.
        self.closed = true;
        // Release the buffers' capacity even when the close flushed
        // nothing: a closed recorder holds no rows, so it holds no row
        // capacity either. A post-close `push_row` regrows from empty.
        self.timestamp_buf = Vec::new();
        for buf in &mut self.value_bufs {
            *buf = Vec::new();
        }
        Ok(())
    }

    /// Returns the batches the report retained: every flushed batch for a
    /// `Memory` destination, empty for a file destination.
    #[must_use]
    pub fn flushed_batches(&self) -> &[RecordBatch] {
        &self.flushed_batches
    }

    /// Flush remaining rows, publish the report's file, and return summary
    /// statistics for it.
    pub fn finish(mut self) -> Result<OutputSummary, OutputError> {
        self.flush_and_close()?;

        let byte_size = self
            .destination
            .path()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |meta| meta.len());

        Ok(OutputSummary {
            row_count: self.total_rows,
            byte_size,
            path: self.destination.path().cloned().unwrap_or_default(),
        })
    }

    /// The Arrow schema this recorder was constructed with, including any
    /// field metadata (for example, telemetry-unit provenance) attached
    /// before construction.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        self.schema.as_ref()
    }

    /// Number of rows currently buffered (not yet flushed).
    #[must_use]
    pub fn buffered_rows(&self) -> usize {
        self.timestamp_buf.len()
    }

    /// Total rows written (flushed + buffered).
    #[must_use]
    pub fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// Batches the recorder has built (and delivered) so far, the final
    /// partial batch included.
    #[must_use]
    pub fn batches_built(&self) -> u64 {
        self.batches_built
    }

    /// The chunk size the recorder flushes at: what a rows snapshot
    /// carries, and what a restore refuses a mismatch with.
    #[must_use]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Build a `RecordBatch` from the current buffer, draining buffers to
    /// avoid cloning and handing each drained buffer to Arrow zero-copy.
    /// After this call, all buffers are empty.
    ///
    /// `preallocate_next` sizes the replacement timestamp and value
    /// buffers to the chunk size, so consecutive chunks allocate once per
    /// chunk instead of geometrically re-growing; the final close passes
    /// `false`.
    fn build_batch(&mut self, preallocate_next: bool) -> Result<RecordBatch, OutputError> {
        let next_capacity = if preallocate_next { self.chunk_size } else { 0 };
        let mut columns: Vec<Arc<dyn arrow::array::Array>> =
            Vec::with_capacity(self.schema.fields().len());

        // Drain timestamp buffer into a TimestampMillisecondArray (avoids
        // clone); the Time field's type pins the array type.
        let timestamps =
            std::mem::replace(&mut self.timestamp_buf, Vec::with_capacity(next_capacity));
        columns.push(Arc::new(TimestampMillisecondArray::from(timestamps)));

        // Drain each f64 buffer into a Float64Array carrying the rows'
        // nulls. `finish` returns `None` when the column held no nulls, so
        // the all-valid common case builds no validity bitmap at all; when
        // it returns `Some`, the invalid physical payload slots are zeroed
        // so a null cell's payload is a deterministic 0.0 (never a stale
        // or non-finite value left under a null bit).
        for (buf, builder) in self
            .value_bufs
            .iter_mut()
            .zip(self.null_builders.iter_mut())
        {
            let mut data = std::mem::replace(buf, Vec::with_capacity(next_capacity));
            let nulls = builder.finish();
            if let Some(ref nulls) = nulls {
                for (row, value) in data.iter_mut().enumerate() {
                    if nulls.is_null(row) {
                        *value = 0.0;
                    }
                }
            }
            columns.push(Arc::new(Float64Array::new(ScalarBuffer::from(data), nulls)));
        }

        let batch = RecordBatch::try_new(Arc::clone(&self.schema), columns)?;
        Ok(batch)
    }
}

/// One row's per-column validity as the recorder's append path consumes
/// it: a `bool` per column, the all-valid fast path, or a packed `u64`
/// bitmap with bit `c` of word `c / 64` set for a valid column `c`.
enum RowValidity<'a> {
    Slice(&'a [bool]),
    AllValid,
    Bits(&'a [u64]),
}

impl RowValidity<'_> {
    /// Validates the shape against `columns` value columns. Runs before
    /// any mutation, so a rejected row leaves the recorder untouched.
    fn validate(&self, columns: usize) -> Result<(), OutputError> {
        match self {
            RowValidity::Slice(valid) => {
                if valid.len() != columns {
                    return Err(OutputError::ColumnMismatch {
                        expected: columns,
                        got: valid.len(),
                    });
                }
                Ok(())
            }
            RowValidity::AllValid => Ok(()),
            RowValidity::Bits(words) => {
                let expected = columns.div_ceil(u64::BITS as usize);
                if words.len() != expected {
                    return Err(OutputError::ValidityBitmapMismatch {
                        expected,
                        got: words.len(),
                    });
                }
                Ok(())
            }
        }
    }

    /// Whether column `column` is valid in this row. Callers validate the
    /// shape first, so every index is in bounds.
    fn is_valid(&self, column: usize) -> bool {
        match self {
            RowValidity::Slice(valid) => valid[column],
            RowValidity::AllValid => true,
            RowValidity::Bits(words) => {
                words[column / u64::BITS as usize] & (1 << (column % u64::BITS as usize)) != 0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::Float64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    use super::*;
    use crate::callback::{BatchCallback, BatchContext, CallbackError, TIMESTEP_REPORT};

    fn test_schema() -> Schema {
        Schema::new(vec![
            Field::new(
                "Time",
                DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("Total Electric Power (kW)", DataType::Float64, true),
            Field::new("Total Gas Power (therms/hour)", DataType::Float64, true),
        ])
    }

    fn recorder_at(schema: Schema, path: &Path, chunk: usize) -> StreamingRecorder {
        StreamingRecorder::new(
            schema,
            chunk,
            Destination::Parquet {
                path: path.to_path_buf(),
                overwrite: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn parquet_round_trip_preserves_values() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let mut recorder = recorder_at(schema, &path, 100);

        let test_values: Vec<(f64, f64)> = vec![
            (1.5, 0.3),
            (2.7, 0.0),
            (f64::MAX, f64::MIN),
            (0.0, 0.0),
            (std::f64::consts::PI, std::f64::consts::E),
        ];

        for (i, (e, g)) in test_values.iter().enumerate() {
            recorder
                .push_row(
                    i64::try_from(i).expect("row index") * 60_000,
                    &[*e, *g],
                    &[true, true],
                )
                .unwrap();
        }

        let summary = recorder.finish().unwrap();
        assert_eq!(summary.row_count, 5);
        assert!(summary.byte_size > 0);

        // Read back and verify bit-exact values.
        let file = File::open(&path).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap();

        let mut all_e = Vec::new();
        let mut all_g = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let e_col = batch
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            let g_col = batch
                .column(2)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            for i in 0..batch.num_rows() {
                all_e.push(e_col.value(i));
                all_g.push(g_col.value(i));
            }
        }

        for (i, (expected_e, expected_g)) in test_values.iter().enumerate() {
            assert_eq!(
                all_e[i].to_bits(),
                expected_e.to_bits(),
                "electric power mismatch at row {i}"
            );
            assert_eq!(
                all_g[i].to_bits(),
                expected_g.to_bits(),
                "gas power mismatch at row {i}"
            );
        }
    }

    #[test]
    fn csv_round_trip_produces_valid_output() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.csv");

        let schema = test_schema();
        let mut recorder = StreamingRecorder::new(
            schema,
            100,
            Destination::Csv {
                path: path.clone(),
                overwrite: false,
            },
        )
        .unwrap();

        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder
            .push_row(60_000, &[3.0, 4.0], &[true, true])
            .unwrap();

        let summary = recorder.finish().unwrap();
        assert_eq!(summary.row_count, 2);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("Total Electric Power (kW)"));
        assert!(contents.contains("1.0"));
    }

    #[test]
    fn flush_count_matches_chunk_size() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let chunk_size = 10_000;
        let total_rows = 100_000;
        let mut recorder = recorder_at(schema, &path, chunk_size);

        for i in 0..total_rows {
            recorder
                .push_row(
                    i64::try_from(i).expect("row index"),
                    &[i as f64, 0.0],
                    &[true, true],
                )
                .unwrap();
        }

        // After 100k rows with chunk_size=10k, buffer should be empty
        // (last push_row triggered the 10th flush).
        assert_eq!(recorder.buffered_rows(), 0);
        assert_eq!(recorder.total_rows(), total_rows);
        let summary = recorder.finish().unwrap();
        assert_eq!(summary.row_count, total_rows);
    }

    /// `zero_row_run_creates_no_file`: a recorder that closed with zero
    /// rows published no file at all (the declared replacement for
    /// `finish_on_empty_recorder_produces_valid_file`).
    #[test]
    fn zero_row_run_creates_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let recorder = recorder_at(schema, &path, 100);

        let summary = recorder.finish().unwrap();
        assert_eq!(summary.row_count, 0);
        assert!(
            !path.exists(),
            "a zero-row run creates no file, not even an empty one"
        );
        let files: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            files.is_empty(),
            "no partial file survives a zero-row run either"
        );
    }

    #[test]
    fn column_mismatch_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let mut recorder = recorder_at(schema, &path, 100);

        let result = recorder.push_row(0, &[1.0], &[true]); // 1 value, expects 2
        assert!(result.is_err());
    }

    #[test]
    fn partial_chunk_flushed_on_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let mut recorder = recorder_at(schema, &path, 1000);

        for i in 0..5 {
            recorder
                .push_row(i64::from(i), &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        assert_eq!(recorder.buffered_rows(), 5);
        assert!(
            !path.exists(),
            "the file is created lazily at the first batch, not at construction"
        );

        let summary = recorder.finish().unwrap();
        assert_eq!(summary.row_count, 5);

        // Verify Parquet has 5 rows.
        let file = File::open(&path).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap();
        let total: usize = reader.filter_map(Result::ok).map(|b| b.num_rows()).sum();
        assert_eq!(total, 5);
    }

    /// Structural: a recorder with no callback attached constructs no
    /// adapter, so a run that never attaches one pays a branch per flush
    /// and nothing else.
    #[test]
    fn no_callback_report_constructs_no_adapter() {
        let schema = test_schema();
        let recorder = StreamingRecorder::new(schema, 10, Destination::Memory).unwrap();
        assert!(recorder.callback.is_none());
    }

    #[test]
    fn zero_chunk_size_rejected() {
        let result = StreamingRecorder::new(test_schema(), 0, Destination::Memory);
        assert!(matches!(result, Err(OutputError::InvalidChunkSize)));
    }

    #[test]
    fn memory_destination_retains_batches() {
        let schema = test_schema();
        let mut recorder = StreamingRecorder::new(schema, 10, Destination::Memory).unwrap();

        for i in 0..25 {
            recorder
                .push_row(i64::from(i), &[i as f64, i as f64 * 2.0], &[true, true])
                .unwrap();
        }
        // 25 rows with chunk_size=10 → 2 flushes triggered by push_row.
        assert_eq!(recorder.flushed_batches().len(), 2);

        recorder.finish().unwrap();
    }

    #[test]
    fn file_destination_does_not_retain_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let chunk_size = 50;
        let total_rows = 10 * chunk_size; // exercise 10x chunk_size
        let mut recorder = recorder_at(test_schema(), &path, chunk_size);

        for i in 0..total_rows {
            recorder
                .push_row(
                    i64::try_from(i).expect("row index"),
                    &[i as f64, 0.0],
                    &[true, true],
                )
                .unwrap();
        }
        // A file destination streams: flushed batches are written and
        // dropped, never retained.
        assert!(recorder.flushed_batches().is_empty());
        assert_eq!(recorder.total_rows(), total_rows);

        recorder.finish().unwrap();
    }

    #[test]
    fn existing_target_without_overwrite_fails_at_construction() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");
        std::fs::write(&path, b"existing").unwrap();

        let err = StreamingRecorder::new(
            test_schema(),
            100,
            Destination::Parquet {
                path: path.clone(),
                overwrite: false,
            },
        );
        let err = err
            .err()
            .expect("an existing target without overwrite fails at freeze");
        assert!(
            err.to_string().contains("out.parquet"),
            "the error names the path, got: {err}"
        );
    }

    #[test]
    fn overwrite_true_replaces_target() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");
        std::fs::write(&path, b"existing").unwrap();

        let schema = test_schema();
        let mut recorder = StreamingRecorder::new(
            schema,
            100,
            Destination::Parquet {
                path: path.clone(),
                overwrite: true,
            },
        )
        .unwrap();
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder.finish().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_ne!(&bytes[..3], b"exi", "the target was replaced");
        // No partial file survives.
        let files: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "exactly the published target remains");
    }

    #[test]
    fn missing_parent_dir_is_io_error_naming_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("missing_dir").join("out.parquet");

        let err = StreamingRecorder::new(
            test_schema(),
            100,
            Destination::Parquet {
                path: path.clone(),
                overwrite: false,
            },
        );
        let err = err
            .err()
            .expect("a missing parent directory fails at freeze");
        assert!(
            err.to_string().contains("out.parquet"),
            "the error names the path, got: {err}"
        );
    }

    #[test]
    fn publish_leaves_no_partial_file_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.csv");

        let schema = test_schema();
        let mut recorder = StreamingRecorder::new(
            schema,
            2,
            Destination::Csv {
                path: path.clone(),
                overwrite: false,
            },
        )
        .unwrap();
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder.push_row(1, &[3.0, 4.0], &[true, true]).unwrap();
        // The chunk flushed: the partial file exists mid-run.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
        let partial_is_hidden = std::fs::read_dir(tmp.path())
            .unwrap()
            .all(|e| e.unwrap().file_name().to_string_lossy().starts_with('.'));
        assert!(partial_is_hidden, "the mid-run file is the hidden partial");

        recorder.finish().unwrap();
        assert!(path.exists());
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "the partial is gone; exactly the published target remains"
        );
    }

    #[test]
    fn discard_partial_removes_the_streaming_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let mut recorder = recorder_at(schema, &path, 1);
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);

        recorder.discard_partial();
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "a failed run leaves no partial file"
        );
    }

    #[test]
    fn second_close_is_a_noop_not_a_second_publish() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");

        let schema = test_schema();
        let mut recorder = recorder_at(schema, &path, 100);
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder.flush_and_close().unwrap();
        recorder.flush_and_close().unwrap();
        assert!(path.exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn link_capability_errors_classify_as_hard_link_unavailable() {
        // The capability refusals: a filesystem that reports the operation
        // unsupported, and one that refuses the cross-device link.
        for source in [
            std::io::Error::from(std::io::ErrorKind::Unsupported),
            std::io::Error::from(std::io::ErrorKind::CrossesDevices),
        ] {
            assert!(
                super::hard_link_unavailable(&source),
                "{source} must classify as a link-capability failure"
            );
        }
    }

    #[test]
    fn eperm_and_ordinary_errors_classify_as_path_errors() {
        // EPERM, the errno a filesystem that merely refuses links raises:
        // a raw OS error, not an ErrorKind construction.
        let eperm = std::io::Error::from_raw_os_error(1);
        assert_eq!(eperm.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !super::hard_link_unavailable(&eperm),
            "EPERM is a path error, not a link-capability failure"
        );
        for source in [
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            std::io::Error::from(std::io::ErrorKind::NotFound),
            std::io::Error::other("something else"),
        ] {
            assert!(
                !super::hard_link_unavailable(&source),
                "{source} must classify as a path error"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_link_refusal_from_the_os_is_a_path_error() {
        // The integration probe: the one link refusal a test filesystem
        // can raise portably is link(2) on a directory, EPERM on Linux.
        // The real error must land in the path-error class, the class the
        // publish reports as PathIo.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let err = std::fs::hard_link(&dir, tmp.path().join("target"))
            .expect_err("directories do not hard link");
        assert!(
            !super::hard_link_unavailable(&err),
            "the OS refused the link with {err} ({:?}); it must classify as a path error",
            err.kind()
        );
    }

    #[test]
    fn two_recorders_never_share_a_partial_name() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = test_schema();
        let first = StreamingRecorder::new(
            schema.clone(),
            10,
            Destination::Csv {
                path: tmp.path().join("a.csv"),
                overwrite: false,
            },
        )
        .unwrap();
        let second = StreamingRecorder::new(
            schema,
            10,
            Destination::Csv {
                path: tmp.path().join("b.csv"),
                overwrite: false,
            },
        )
        .unwrap();
        assert_ne!(
            first.partial_path, second.partial_path,
            "two recorder creations in one process produce distinct partial names"
        );
    }

    fn memory_recorder(schema: &Schema, chunk: usize) -> StreamingRecorder {
        StreamingRecorder::new(schema.clone(), chunk, Destination::Memory).unwrap()
    }

    fn rows_of(batches: &[RecordBatch]) -> Vec<(i64, Vec<u64>)> {
        let mut out = Vec::new();
        for batch in batches {
            let ts = batch
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("timestamp column");
            let values: Vec<&Float64Array> = batch
                .columns()
                .iter()
                .skip(1)
                .map(|c| {
                    c.as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("f64 column")
                })
                .collect();
            for r in 0..batch.num_rows() {
                out.push((
                    ts.value(r),
                    values.iter().map(|c| c.value(r).to_bits()).collect(),
                ));
            }
        }
        out
    }

    /// A recorder's rows snapshot restores a fresh recorder to the same
    /// state: the flushed batches bitwise (values, timestamps, order), the
    /// buffered tail, and the counters.
    #[test]
    fn recorder_rows_snapshot_restores_flushed_batches_and_buffers_bitwise() {
        let schema = test_schema();
        let mut original = memory_recorder(&schema, 4);
        for i in 0..9_i64 {
            original
                .push_row(
                    1_000 * i,
                    &[i as f64 * 1.5, i as f64 * -0.25],
                    &[true, true],
                )
                .unwrap();
        }
        // 9 rows at chunk 4: two full flushes, one buffered row.
        assert_eq!(original.buffered_rows(), 1);
        assert_eq!(original.batches_built(), 2);

        let snapshot = original.rows_snapshot();
        assert_eq!(
            snapshot.chunk_size, 4,
            "the section carries the writing run's chunk size"
        );
        let json = serde_json::to_string(&snapshot).expect("serialize the snapshot");
        let decoded: ReportRowsSnapshot = serde_json::from_str(&json).expect("decode");

        let mut restored = memory_recorder(&schema, 4);
        restored.restore_rows(&decoded).expect("restore");
        assert_eq!(restored.total_rows(), 9);
        assert_eq!(restored.buffered_rows(), 1);
        assert_eq!(restored.batches_built(), 2);
        let before = rows_of(original.flushed_batches());
        let after = rows_of(restored.flushed_batches());
        assert_eq!(
            before, after,
            "the flushed batches are bitwise the original's"
        );

        // And the restored recorder keeps recording exactly as the
        // original: the next flush builds the third batch.
        original
            .push_row(9_000, &[13.5, -2.25], &[true, true])
            .unwrap();
        restored
            .push_row(9_000, &[13.5, -2.25], &[true, true])
            .unwrap();
        assert_eq!(
            original.flushed_batches().len(),
            restored.flushed_batches().len()
        );
        let a = rows_of(original.flushed_batches());
        let b = rows_of(restored.flushed_batches());
        assert_eq!(a, b, "the post-restore batches continue bitwise");
    }

    /// A snapshot written at another chunk size is refused by name: the
    /// resumed batches' shapes would differ from the writing run's, and
    /// the refusal must name the chunk sizes, not blame the rows.
    #[test]
    fn restore_rows_accepts_an_empty_non_nullable_report() {
        let schema = Schema::new(vec![
            Field::new(
                "Time",
                DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("required", DataType::Float64, false),
            Field::new("also_required", DataType::Float64, false),
        ]);
        let mut recorder = memory_recorder(&schema, 2);
        let empty = recorder.rows_snapshot();
        recorder
            .restore_rows(&empty)
            .expect("an empty report has no null cells, even with required columns");
        assert_eq!(recorder.rows_snapshot(), empty);
    }

    #[test]
    fn restore_rows_rejects_nulls_in_non_nullable_columns_without_mutating() {
        let schema = Schema::new(vec![
            Field::new(
                "Time",
                DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("required", DataType::Float64, false),
        ]);
        let mut recorder = memory_recorder(&schema, 2);
        recorder.push_row_all_valid(0, &[1.0]).unwrap();
        recorder.push_row_all_valid(1, &[2.0]).unwrap();
        recorder.push_row_all_valid(2, &[3.0]).unwrap();
        let before = recorder.rows_snapshot();
        let mut invalid = before.clone();
        invalid.valid[0] = false;

        let err = recorder
            .restore_rows(&invalid)
            .expect_err("a null in a non-nullable column is refused");
        assert!(
            err.to_string().contains("non-nullable"),
            "the error names the schema violation: {err}"
        );
        assert_eq!(
            recorder.rows_snapshot(),
            before,
            "the rejected restore leaves every retained and buffered row untouched"
        );
    }

    #[test]
    fn recorder_rows_snapshot_refuses_a_foreign_chunk_size_by_name() {
        let schema = test_schema();
        let mut original = memory_recorder(&schema, 4);
        for i in 0..9_i64 {
            original
                .push_row(
                    1_000 * i,
                    &[i as f64 * 1.5, i as f64 * -0.25],
                    &[true, true],
                )
                .unwrap();
        }
        let snapshot = original.rows_snapshot();

        let mut other = memory_recorder(&schema, 2);
        let err = other
            .restore_rows(&snapshot)
            .expect_err("a foreign chunk size refuses the restore")
            .to_string();
        assert!(
            err.contains("chunk size 4") && err.contains("this run uses 2"),
            "the refusal names both chunk sizes: {err}"
        );
    }

    /// The batch-count check alone lets a chunk-size drift through when
    /// the row count rebuilds the same batch count both ways (100 flushed
    /// rows: one batch at chunk 100, one at chunk 150): the carried chunk
    /// size is what refuses it, so a resumed run's batches cannot be
    /// re-chunked out of the writing run's shapes.
    #[test]
    fn recorder_rows_snapshot_refuses_a_chunk_drift_the_batch_count_misses() {
        let schema = test_schema();
        let mut original = memory_recorder(&schema, 100);
        for i in 0..100_i64 {
            original
                .push_row(1_000 * i, &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        assert_eq!(original.batches_built(), 1);
        let snapshot = original.rows_snapshot();

        let mut other = memory_recorder(&schema, 150);
        let err = other
            .restore_rows(&snapshot)
            .expect_err("the chunk drift must not re-chunk the batches")
            .to_string();
        assert!(
            err.contains("chunk size 100") && err.contains("this run uses 150"),
            "the refusal names both chunk sizes: {err}"
        );
    }

    /// A restored recorder's next callback delivery carries the batch
    /// index the interrupted run reached, so a resumed run's callback
    /// stream continues the original's.
    #[test]
    fn restored_recorder_continues_the_callback_index() {
        use std::sync::atomic::AtomicU64;

        struct Counting(std::sync::Arc<AtomicU64>);
        impl BatchCallback for Counting {
            fn on_batch(
                &mut self,
                ctx: &BatchContext<'_>,
                _batch: &RecordBatch,
            ) -> Result<(), CallbackError> {
                self.0.store(ctx.batch_index, Ordering::SeqCst);
                Ok(())
            }
        }

        let schema = test_schema();
        let mut original = memory_recorder(&schema, 4);
        let seen = std::sync::Arc::new(AtomicU64::new(0));
        original.attach_callback(CallbackAttachment::new(
            TIMESTEP_REPORT,
            1,
            Box::new(Counting(std::sync::Arc::clone(&seen))),
        ));
        for i in 0..9_i64 {
            original
                .push_row(1_000 * i, &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        // Two deliveries: indices 0 and 1.
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        let snapshot = original.rows_snapshot();
        let mut restored = memory_recorder(&schema, 4);
        restored.restore_rows(&snapshot).expect("restore");
        restored.attach_callback(CallbackAttachment::new(
            TIMESTEP_REPORT,
            1,
            Box::new(Counting(std::sync::Arc::clone(&seen))),
        ));
        // The next flush delivers with the continued index 2.
        restored
            .push_row(9_000, &[9.0, 0.0], &[true, true])
            .unwrap();
        restored.flush().unwrap();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            2,
            "the restored recorder's deliveries continue the interrupted run's index"
        );
    }

    /// `restored` stages a validated replacement recorder: the live
    /// recorder is untouched on success, and a refused section leaves it
    /// exactly as it was, so a two-phase restore can discard the
    /// replacement without a rollback.
    #[test]
    fn recorder_rows_snapshot_restored_replacement_leaves_the_live_one_untouched() {
        let schema = test_schema();
        let mut live = memory_recorder(&schema, 4);
        for i in 0..9_i64 {
            live.push_row(
                1_000 * i,
                &[i as f64 * 1.5, i as f64 * -0.25],
                &[true, true],
            )
            .unwrap();
        }
        let before = rows_of(live.flushed_batches());
        let counters = (
            live.total_rows(),
            live.buffered_rows(),
            live.batches_built(),
        );

        let snapshot = live.rows_snapshot();
        let replacement = live.restored(&snapshot).expect("the section restores");
        assert_eq!(replacement.total_rows(), counters.0);
        assert_eq!(rows_of(replacement.flushed_batches()), before);
        assert_eq!(
            (
                live.total_rows(),
                live.buffered_rows(),
                live.batches_built()
            ),
            counters,
            "building the replacement leaves the live recorder unchanged"
        );
        assert_eq!(rows_of(live.flushed_batches()), before);

        let mut foreign = snapshot.clone();
        foreign.chunk_size = 8;
        let err = live
            .restored(&foreign)
            .map(|_| ())
            .expect_err("the foreign chunk size refuses the replacement");
        assert!(err.to_string().contains("chunk size"), "{err}");
        assert_eq!(rows_of(live.flushed_batches()), before);
    }

    /// The replacement carries the source recorder's attached callback, so a
    /// two-phase restore does not silently drop a caller's batch sink: the
    /// replacement's next flush continues the source's delivery index.
    #[test]
    fn recorder_rows_snapshot_restored_replacement_carries_the_attached_callback() {
        struct Counting(std::sync::Arc<std::sync::Mutex<Vec<u64>>>);
        impl BatchCallback for Counting {
            fn on_batch(
                &mut self,
                ctx: &BatchContext<'_>,
                _batch: &RecordBatch,
            ) -> Result<(), CallbackError> {
                self.0.lock().unwrap().push(ctx.batch_index);
                Ok(())
            }
        }

        let schema = test_schema();
        let mut live = memory_recorder(&schema, 4);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        live.attach_callback(CallbackAttachment::new(
            TIMESTEP_REPORT,
            1,
            Box::new(Counting(std::sync::Arc::clone(&seen))),
        ));
        for i in 0..9_i64 {
            live.push_row(1_000 * i, &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        assert_eq!(*seen.lock().unwrap(), [0, 1]);

        let snapshot = live.rows_snapshot();
        let mut replacement = live.restored(&snapshot).expect("the section restores");
        assert_eq!(
            *seen.lock().unwrap(),
            [0, 1],
            "staging the replacement does not replay historical batches"
        );
        replacement
            .push_row(9_000, &[9.0, 0.0], &[true, true])
            .unwrap();
        replacement.flush().unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [0, 1, 2],
            "the replacement's next delivery continues the source recorder's index"
        );
    }

    /// Asserts two batch streams carry the same rows: timestamps, values
    /// (on bits), and null bitmaps, in order.
    fn assert_same_batches(left: &[RecordBatch], right: &[RecordBatch]) {
        assert_eq!(left.len(), right.len(), "batch count");
        for (l, r) in left.iter().zip(right) {
            assert_eq!(l.num_rows(), r.num_rows(), "row count");
            assert_eq!(l.num_columns(), r.num_columns(), "column count");
            let lt = l
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("timestamp column");
            let rt = r
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("timestamp column");
            assert_eq!(lt.values(), rt.values(), "timestamps");
            for c in 1..l.num_columns() {
                assert_eq!(l.column(c).nulls(), r.column(c).nulls(), "column {c} nulls");
                let lc = l
                    .column(c)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("f64 column");
                let rc = r
                    .column(c)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("f64 column");
                // Compare the payloads on bits: a valid NaN cell is not
                // equal to itself by `f64` comparison.
                assert_eq!(
                    lc.values().iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    rc.values().iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "column {c} values"
                );
            }
        }
    }

    /// The all-valid fast path records the same rows as the general
    /// validity-slice path.
    #[test]
    fn push_row_all_valid_matches_push_row() {
        let schema = test_schema();
        let mut via_slice = memory_recorder(&schema, 3);
        let mut via_fast = memory_recorder(&schema, 3);
        for i in 0..7_i64 {
            let values = [i as f64, i as f64 * -2.0];
            via_slice
                .push_row(1_000 * i, &values, &[true, true])
                .unwrap();
            via_fast.push_row_all_valid(1_000 * i, &values).unwrap();
        }
        via_slice.flush_and_close().unwrap();
        via_fast.flush_and_close().unwrap();
        assert_same_batches(via_slice.flushed_batches(), via_fast.flushed_batches());
    }

    /// The three recorder hand-offs publish identical Parquet and CSV
    /// files for the same rows: a report's projection never changes its
    /// published output, only how the row reaches the recorder.
    #[test]
    fn hand_offs_publish_identical_csv_and_parquet() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = test_schema();
        let rows: [(i64, [f64; 2], [bool; 2]); 4] = [
            (0, [1.0, 2.0], [true, true]),
            (1_000, [3.0, 4.0], [true, false]),
            (2_000, [5.0, 6.0], [false, true]),
            (3_000, [7.0, 8.0], [true, true]),
        ];

        // Parquet: the validity slice against the packed bitmap.
        let slice_path = tmp.path().join("slice.parquet");
        let bits_path = tmp.path().join("bits.parquet");
        let mut slice = recorder_at(schema.clone(), &slice_path, 2);
        let mut bits = recorder_at(schema.clone(), &bits_path, 2);
        for (timestamp, values, valid) in rows {
            slice.push_row(timestamp, &values, &valid).unwrap();
            bits.push_row_bits(
                timestamp,
                &values,
                &[u64::from(valid[0]) | (u64::from(valid[1]) << 1)],
            )
            .unwrap();
        }
        slice.finish().unwrap();
        bits.finish().unwrap();
        assert_eq!(
            read_parquet_rows(&slice_path),
            read_parquet_rows(&bits_path),
            "the packed-bitmap hand-off publishes the same Parquet rows"
        );

        // CSV: the validity slice against the all-valid fast path.
        let slice_path = tmp.path().join("slice.csv");
        let fast_path = tmp.path().join("fast.csv");
        let mut slice = StreamingRecorder::new(
            schema.clone(),
            2,
            Destination::Csv {
                path: slice_path.clone(),
                overwrite: false,
            },
        )
        .unwrap();
        let mut fast = StreamingRecorder::new(
            schema.clone(),
            2,
            Destination::Csv {
                path: fast_path.clone(),
                overwrite: false,
            },
        )
        .unwrap();
        for (timestamp, values, _) in rows {
            slice.push_row(timestamp, &values, &[true, true]).unwrap();
            fast.push_row_all_valid(timestamp, &values).unwrap();
        }
        slice.finish().unwrap();
        fast.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(&slice_path).unwrap(),
            std::fs::read_to_string(&fast_path).unwrap(),
            "the all-valid hand-off publishes the same CSV bytes"
        );
    }

    /// A published Parquet file's rows as `(timestamp, value bits,
    /// validity)` tuples, in row order.
    fn read_parquet_rows(path: &Path) -> Vec<(i64, Vec<u64>, Vec<bool>)> {
        let file = File::open(path).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap();
        let mut out = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let timestamps = batch
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("timestamp column");
            let columns: Vec<&Float64Array> = batch
                .columns()
                .iter()
                .skip(1)
                .map(|c| {
                    c.as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("f64 column")
                })
                .collect();
            for row in 0..batch.num_rows() {
                out.push((
                    timestamps.value(row),
                    columns.iter().map(|c| c.value(row).to_bits()).collect(),
                    columns.iter().map(|c| c.is_valid(row)).collect(),
                ));
            }
        }
        out
    }

    /// The packed-bitmap path records the same rows as the general
    /// validity-slice path, nulls and all.
    #[test]
    fn push_row_bits_matches_push_row_for_arbitrary_validity() {
        let schema = test_schema();
        let mut via_slice = memory_recorder(&schema, 3);
        let mut via_bits = memory_recorder(&schema, 3);
        let cases: [(i64, [f64; 2], [bool; 2]); 4] = [
            (0, [1.0, 2.0], [true, true]),
            (1_000, [3.0, 4.0], [true, false]),
            (2_000, [5.0, 6.0], [false, true]),
            (3_000, [7.0, 8.0], [false, false]),
        ];
        for (timestamp, values, valid) in cases {
            via_slice.push_row(timestamp, &values, &valid).unwrap();
            let words = [u64::from(valid[0]) | (u64::from(valid[1]) << 1)];
            via_bits.push_row_bits(timestamp, &values, &words).unwrap();
        }
        via_slice.flush_and_close().unwrap();
        via_bits.flush_and_close().unwrap();
        assert_same_batches(via_slice.flushed_batches(), via_bits.flushed_batches());
    }

    /// Packed validity agrees with validity slices at the empty, first-word,
    /// and word-boundary widths. Padding bits above the final real column
    /// are deliberately set and must not affect the recorded cells.
    #[test]
    fn push_row_bits_matches_slices_at_word_boundaries_and_ignores_padding() {
        for width in [0usize, 1, 63, 64, 65] {
            let mut fields = vec![Field::new(
                "Time",
                DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, None),
                false,
            )];
            fields.extend(
                (0..width).map(|column| Field::new(format!("c{column}"), DataType::Float64, true)),
            );
            let schema = Schema::new(fields);
            let mut via_slice = memory_recorder(&schema, 2);
            let mut via_bits = memory_recorder(&schema, 2);
            let values: Vec<f64> = (0..width).map(|column| column as f64 + 0.5).collect();
            let valid: Vec<bool> = (0..width).map(|column| column % 3 != 0).collect();
            let mut words = vec![u64::MAX; width.div_ceil(u64::BITS as usize)];
            for (column, &is_valid) in valid.iter().enumerate() {
                if !is_valid {
                    words[column / u64::BITS as usize] &= !(1u64 << (column % u64::BITS as usize));
                }
            }

            via_slice.push_row(1_000, &values, &valid).unwrap();
            via_bits.push_row_bits(1_000, &values, &words).unwrap();
            via_slice.flush_and_close().unwrap();
            via_bits.flush_and_close().unwrap();

            assert_same_batches(via_slice.flushed_batches(), via_bits.flushed_batches());
        }
    }

    /// A wrong validity word count is refused by name before any mutation:
    /// the recorder is untouched and a correct row still records.
    #[test]
    fn push_row_bits_rejects_a_wrong_word_count_without_mutating() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 10);
        let before = recorder.rows_snapshot();
        let err = recorder
            .push_row_bits(0, &[1.0, 2.0], &[0b11, 0b00])
            .expect_err("two words for a two-column row is refused");
        assert!(
            matches!(
                err,
                OutputError::ValidityBitmapMismatch {
                    expected: 1,
                    got: 2
                }
            ),
            "got: {err:?}"
        );
        assert_eq!(
            recorder.rows_snapshot(),
            before,
            "the rejected row leaves every buffered value and validity bit untouched"
        );
        recorder
            .push_row_bits(0, &[1.0, 2.0], &[0b11])
            .expect("a correct row still records");
        assert_eq!(recorder.buffered_rows(), 1);

        let before = recorder.rows_snapshot();
        let err = recorder
            .push_row_bits(1, &[3.0, 4.0], &[])
            .expect_err("too few words are also refused");
        assert!(matches!(
            err,
            OutputError::ValidityBitmapMismatch {
                expected: 1,
                got: 0
            }
        ));
        assert_eq!(
            recorder.rows_snapshot(),
            before,
            "the rejected row leaves the existing buffered row untouched"
        );
    }

    /// A wrong validity slice length is refused by name before any
    /// mutation.
    #[test]
    fn push_row_rejects_a_wrong_validity_length_without_mutating() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 10);
        recorder.push_row(0, &[1.0, 2.0], &[true, false]).unwrap();
        let before = recorder.rows_snapshot();
        let err = recorder
            .push_row(0, &[1.0, 2.0], &[true])
            .expect_err("one validity entry for a two-column row is refused");
        assert!(
            matches!(
                err,
                OutputError::ColumnMismatch {
                    expected: 2,
                    got: 1
                }
            ),
            "got: {err:?}"
        );
        assert_eq!(
            recorder.rows_snapshot(),
            before,
            "the rejected row leaves the existing buffered row untouched"
        );
    }

    /// A null cell's physical payload is a deterministic 0.0, never the
    /// stale or non-finite value the caller left under the null bit.
    #[test]
    fn mixed_validity_zeroes_invalid_physical_payload_slots() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 10);
        recorder
            .push_row(0, &[1.5, f64::NAN], &[true, false])
            .unwrap();
        recorder.flush_and_close().unwrap();
        let batch = &recorder.flushed_batches()[0];
        let valid_column = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64 column");
        assert!(valid_column.is_valid(0));
        assert_eq!(valid_column.value(0).to_bits(), 1.5f64.to_bits());
        let null_column = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64 column");
        assert!(null_column.is_null(0));
        assert_eq!(null_column.values()[0].to_bits(), 0.0f64.to_bits());
    }

    /// A mid-run flush leaves the replacement buffers pre-sized to the
    /// chunk size, so consecutive chunks never geometrically re-grow.
    #[test]
    fn mid_run_flush_presizes_the_replacement_buffers() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 8);
        for i in 0..8_i64 {
            recorder
                .push_row(i, &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        assert_eq!(recorder.timestamp_buf.capacity(), 8);
        assert!(recorder.value_bufs.iter().all(|b| b.capacity() == 8));
    }

    /// `flush_and_close` releases the row buffers' capacity even when it
    /// flushed nothing, and a post-close `push_row` still buffers cleanly.
    #[test]
    fn flush_and_close_releases_buffer_capacity_even_when_empty() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 100);
        assert!(recorder.timestamp_buf.capacity() >= 100);
        recorder.flush_and_close().unwrap();
        assert_eq!(recorder.timestamp_buf.capacity(), 0);
        assert!(recorder.value_bufs.iter().all(|b| b.capacity() == 0));
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        assert_eq!(
            recorder.buffered_rows(),
            1,
            "a post-close push still buffers"
        );

        let mut recorder = memory_recorder(&schema, 100);
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder.flush_and_close().unwrap();
        assert_eq!(recorder.timestamp_buf.capacity(), 0);
        assert!(recorder.value_bufs.iter().all(|b| b.capacity() == 0));
    }

    /// An all-valid chunk emits no validity bitmap at all: the common case
    /// costs no null-buffer bytes.
    #[test]
    fn all_valid_chunk_emits_no_null_bitmap() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 4);
        for i in 0..4_i64 {
            recorder
                .push_row(i, &[i as f64, 0.0], &[true, true])
                .unwrap();
        }
        recorder.flush_and_close().unwrap();
        let batch = &recorder.flushed_batches()[0];
        for c in 1..batch.num_columns() {
            assert!(
                batch.column(c).nulls().is_none(),
                "column {c} carries no null bitmap"
            );
        }
    }

    /// `restore_rows` resets each column to a fresh `NullBufferBuilder`:
    /// a recorder whose builder had already materialized a bitmap from a
    /// buffered null must not carry that bitmap into an all-valid restored
    /// chunk.
    #[test]
    fn restore_rows_resets_a_materialized_null_builder() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 4);
        // Two buffered rows with nulls materialize both columns' bitmaps.
        recorder.push_row(0, &[1.0, 2.0], &[true, false]).unwrap();
        recorder.push_row(1, &[3.0, 4.0], &[false, true]).unwrap();
        assert!(
            recorder
                .null_builders
                .iter()
                .all(|builder| builder.as_slice().is_some()),
            "the buffered nulls materialize the bitmaps"
        );

        // A snapshot of the same shape whose buffered rows are all valid.
        let snapshot = ReportRowsSnapshot {
            timestamps: vec![10, 11],
            values: vec![5.0, 6.0, 7.0, 8.0],
            valid: vec![true, true, true, true],
            buffered_rows: 2,
            batches_built: 0,
            chunk_size: 4,
        };
        recorder.restore_rows(&snapshot).expect("restore");
        assert!(
            recorder
                .null_builders
                .iter()
                .all(|builder| builder.as_slice().is_none()),
            "the restore replaces every builder with a fresh one"
        );
        recorder.flush().unwrap();
        let batch = &recorder.flushed_batches()[0];
        for c in 1..batch.num_columns() {
            assert!(
                batch.column(c).nulls().is_none(),
                "a restored all-valid chunk emits no null bitmap"
            );
        }
    }

    /// Restoring into a recorder whose close released its buffers still
    /// pre-sizes the replacement buffers for the next complete chunk.
    #[test]
    fn restore_rows_presizes_released_buffers() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 8);
        recorder.flush_and_close().expect("close");
        assert_eq!(recorder.timestamp_buf.capacity(), 0);

        let snapshot = ReportRowsSnapshot {
            timestamps: vec![10, 11],
            values: vec![5.0, 6.0, 7.0, 8.0],
            valid: vec![true; 4],
            buffered_rows: 2,
            batches_built: 0,
            chunk_size: 8,
        };
        recorder.restore_rows(&snapshot).expect("restore");

        assert_eq!(recorder.timestamp_buf.capacity(), 8);
        assert!(recorder.value_bufs.iter().all(|buf| buf.capacity() == 8));
    }

    /// A rows snapshot restores nulls and values bitwise, flushed prefix
    /// and buffered tail alike.
    #[test]
    fn recorder_rows_snapshot_restores_nulls_and_values_bitwise() {
        let schema = test_schema();
        let mut original = memory_recorder(&schema, 4);
        for i in 0..9_i64 {
            original
                .push_row(1_000 * i, &[i as f64, f64::NAN], &[i % 3 != 0, i % 3 == 0])
                .unwrap();
        }
        let snapshot = original.rows_snapshot();
        let mut restored = memory_recorder(&schema, 4);
        restored.restore_rows(&snapshot).expect("restore");

        original
            .push_row(9_000, &[13.5, -2.25], &[true, true])
            .unwrap();
        restored
            .push_row(9_000, &[13.5, -2.25], &[true, true])
            .unwrap();
        original.flush().unwrap();
        restored.flush().unwrap();
        assert_same_batches(original.flushed_batches(), restored.flushed_batches());
    }

    /// After `flush_and_close` on a file-backed (`Parquet`) recorder, pushing
    /// at least `chunk_size` rows, calling `flush`, and calling
    /// `flush_and_close` again buffers the rows without recreating the partial
    /// file, altering the published file, or incrementing `batches_built`.
    #[test]
    fn post_close_writes_on_parquet_recorder_buffer_without_recreating_partial_or_altering_output()
    {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("published.parquet");
        let chunk_size = 2;
        let mut recorder = recorder_at(test_schema(), &path, chunk_size);

        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder
            .push_row(1_000, &[3.0, 4.0], &[true, true])
            .unwrap();
        recorder.flush_and_close().unwrap();

        let published_bytes_before = std::fs::read(&path).unwrap();
        let batches_after_close = recorder.batches_built();
        assert_eq!(batches_after_close, 1);

        // Push more than `chunk_size` rows after close, then explicitly flush
        // and call `flush_and_close` a second time.
        for i in 0..3_i64 {
            recorder
                .push_row(10_000 + i * 1_000, &[99.0 + i as f64, -1.0], &[true, true])
                .unwrap();
        }
        recorder.flush().unwrap();
        recorder.flush_and_close().unwrap();

        assert_eq!(
            recorder.buffered_rows(),
            3,
            "post-close pushes remain buffered without flushing"
        );
        assert_eq!(
            recorder.batches_built(),
            batches_after_close,
            "post-close pushes and flushes must not build additional batches"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            published_bytes_before,
            "the published Parquet file must remain byte-identical after close"
        );
        let dir_entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            dir_entries.len(),
            1,
            "no partial file may be recreated after close; found {dir_entries:?}"
        );
    }

    /// Restoring a `Memory` recorder after `flush_and_close` clears its closed
    /// state so subsequent rows flush into batches normally.
    #[test]
    fn restore_rows_after_flush_and_close_resumes_flushing() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 2);
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder.flush_and_close().unwrap();
        assert_eq!(recorder.batches_built(), 1);

        let snapshot = ReportRowsSnapshot {
            timestamps: vec![1_000],
            values: vec![3.0, 4.0],
            valid: vec![true, true],
            buffered_rows: 1,
            batches_built: 0,
            chunk_size: 2,
        };
        recorder.restore_rows(&snapshot).expect("restore");
        assert_eq!(recorder.buffered_rows(), 1);
        assert_eq!(recorder.batches_built(), 0);

        // Reaching `chunk_size` flushes a new batch, and `flush_and_close`
        // flushes the final partial batch.
        recorder
            .push_row(2_000, &[5.0, 6.0], &[true, true])
            .unwrap();
        assert_eq!(recorder.buffered_rows(), 0);
        assert_eq!(recorder.batches_built(), 1);
        assert_eq!(recorder.flushed_batches().len(), 1);

        recorder
            .push_row(3_000, &[7.0, 8.0], &[true, true])
            .unwrap();
        recorder.flush_and_close().unwrap();
        assert_eq!(recorder.batches_built(), 2);
        assert_eq!(recorder.flushed_batches().len(), 2);
        assert_eq!(
            rows_of(recorder.flushed_batches()),
            vec![
                (1_000, vec![3.0f64.to_bits(), 4.0f64.to_bits()]),
                (2_000, vec![5.0f64.to_bits(), 6.0f64.to_bits()]),
                (3_000, vec![7.0f64.to_bits(), 8.0f64.to_bits()]),
            ]
        );
    }

    /// Resetting a closed `Memory` recorder clears stale batches and counts,
    /// re-sizes buffers to `chunk_size`, and lets a rerun flush only its own
    /// rows cleanly.
    #[test]
    fn reset_for_rerun_reopens_closed_memory_recorder_with_fresh_buffers() {
        let schema = test_schema();
        let mut recorder = memory_recorder(&schema, 2);
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        recorder
            .push_row(1_000, &[3.0, 4.0], &[true, true])
            .unwrap();
        recorder
            .push_row(2_000, &[5.0, 6.0], &[true, true])
            .unwrap();
        recorder.flush_and_close().unwrap();
        assert_eq!(recorder.total_rows(), 3);
        assert_eq!(recorder.batches_built(), 2);
        assert_eq!(recorder.flushed_batches().len(), 2);

        recorder.reset_for_rerun().expect("memory recorder resets");
        assert_eq!(recorder.total_rows(), 0);
        assert_eq!(recorder.buffered_rows(), 0);
        assert_eq!(recorder.batches_built(), 0);
        assert!(recorder.flushed_batches().is_empty());
        assert_eq!(recorder.timestamp_buf.capacity(), 2);
        assert!(recorder.value_bufs.iter().all(|buf| buf.capacity() == 2));

        recorder
            .push_row(10_000, &[7.0, 8.0], &[true, true])
            .unwrap();
        recorder
            .push_row(11_000, &[9.0, 10.0], &[true, true])
            .unwrap();
        recorder
            .push_row(12_000, &[11.0, 12.0], &[true, true])
            .unwrap();
        recorder.flush_and_close().unwrap();

        assert_eq!(recorder.total_rows(), 3);
        assert_eq!(recorder.batches_built(), 2);
        assert_eq!(recorder.flushed_batches().len(), 2);
        assert_eq!(
            rows_of(recorder.flushed_batches()),
            vec![
                (10_000, vec![7.0f64.to_bits(), 8.0f64.to_bits()]),
                (11_000, vec![9.0f64.to_bits(), 10.0f64.to_bits()]),
                (12_000, vec![11.0f64.to_bits(), 12.0f64.to_bits()]),
            ]
        );
    }

    /// Unused file-backed recorders accept `reset_for_rerun` (prior-segment
    /// restore before step 0), while started or closed file-backed recorders
    /// fail closed without mutating state.
    #[test]
    fn reset_for_rerun_accepts_unused_file_recorder_and_refuses_started_or_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");
        let mut recorder = recorder_at(test_schema(), &path, 2);

        // Fresh, unused file recorder passes validation and stays ready.
        recorder
            .reset_for_rerun()
            .expect("unused file recorder accepts reset");

        // Once a row is recorded, reset fails closed before any mutation.
        recorder.push_row(0, &[1.0, 2.0], &[true, true]).unwrap();
        let err = recorder
            .reset_for_rerun()
            .expect_err("started file recorder must reject reset");
        assert!(
            matches!(err, OutputError::CannotReset { .. }),
            "expected CannotReset, got: {err:?}"
        );
        assert_eq!(recorder.total_rows(), 1);
        assert_eq!(recorder.buffered_rows(), 1);

        // After flush_and_close, reset still fails closed and leaves published output intact.
        recorder.flush_and_close().unwrap();
        let bytes_before = std::fs::read(&path).unwrap();
        let err = recorder
            .reset_for_rerun()
            .expect_err("closed file recorder must reject reset");
        assert!(
            matches!(err, OutputError::CannotReset { .. }),
            "expected CannotReset, got: {err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
    }

    /// Both row restoration and staged replacement refuse a file-backed
    /// recorder, so closed file outputs cannot be reopened by either path.
    #[test]
    fn restore_rows_and_staged_replacement_refuse_non_memory_recorder() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.parquet");
        let mut recorder = recorder_at(test_schema(), &path, 2);
        let empty = ReportRowsSnapshot {
            timestamps: vec![],
            values: vec![],
            valid: vec![],
            buffered_rows: 0,
            batches_built: 0,
            chunk_size: 2,
        };
        let err = recorder
            .restore_rows(&empty)
            .expect_err("file recorder must reject restore_rows");
        assert!(
            matches!(err, OutputError::Snapshot(_)),
            "expected Snapshot error, got: {err:?}"
        );

        let err = recorder
            .restored(&empty)
            .map(|_| ())
            .expect_err("file recorder must reject a staged replacement");
        assert!(
            matches!(err, OutputError::Snapshot(_)),
            "expected Snapshot error, got: {err:?}"
        );
    }
}
