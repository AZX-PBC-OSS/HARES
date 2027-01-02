//! Schedule CSV parser and time-series interpolation.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDateTime, TimeZone, Timelike};
use thiserror::Error;

use crate::weather::WeatherMeta;

/// One schedule column: either a shared materialized value vector or a
/// lazily derived view over one (or two) shared vectors.
///
/// A derived column stores only its source vectors' `Arc`s and its scalar
/// parameters, so a resolver stage that scales a parsed fraction column
/// allocates nothing beyond the value type. Every derived variant's sources
/// are materialized `Arc<Vec<f64>>`s, which caps the derivation depth at one
/// and keeps [`get`](Self::get) strictly O(1) and non-recursive.
///
/// A clone of the owning [`ScheduleTimeSeries`] shares every backing value
/// allocation; a writer detaches only the column it mutates
/// ([`ScheduleTimeSeries::column_mut`]), so read-only clones reuse the value
/// vectors instead of copying them.
#[derive(Clone, Debug)]
pub struct ScheduleColumn(ScheduleColumnRepr);

/// The storage of a [`ScheduleColumn`]. Kept private so a derived variant can
/// only be built through a constructor, which enforces the depth-1 cap.
#[derive(Clone, Debug)]
enum ScheduleColumnRepr {
    /// An owned value vector shared behind an `Arc`.
    Materialized(Arc<Vec<f64>>),
    /// Every row is the same value.
    Constant { value: f64, len: usize },
    /// `source[row] * scale`.
    Scaled { source: Arc<Vec<f64>>, scale: f64 },
    /// `(source[row] * scale) / divisor`.
    ScaledDiv {
        source: Arc<Vec<f64>>,
        scale: f64,
        divisor: f64,
    },
    /// `(left[row] * left_scale) / divisor + (right[row] * right_scale) / divisor`.
    ScaledSumDiv {
        left: Arc<Vec<f64>>,
        left_scale: f64,
        right: Arc<Vec<f64>>,
        right_scale: f64,
        divisor: f64,
    },
}

impl ScheduleColumn {
    /// Wrap an owned value vector.
    #[must_use]
    pub fn from_values(values: Vec<f64>) -> Self {
        Self(ScheduleColumnRepr::Materialized(Arc::new(values)))
    }

    /// Wrap a value vector that is already shared behind an `Arc`, without
    /// copying its values.
    #[must_use]
    pub fn from_shared(values: Arc<Vec<f64>>) -> Self {
        Self(ScheduleColumnRepr::Materialized(values))
    }

    /// A column whose every row is `value`.
    #[must_use]
    pub fn constant(value: f64, len: usize) -> Self {
        Self(ScheduleColumnRepr::Constant { value, len })
    }

    /// `source[row] * scale`, sharing `source`'s storage when it is
    /// materialized and materializing it once otherwise (the depth-1 cap).
    #[must_use]
    pub fn scaled(source: &Self, scale: f64) -> Self {
        Self(ScheduleColumnRepr::Scaled {
            source: source.shared_values(),
            scale,
        })
    }

    /// `(source[row] * scale) / divisor`.
    #[must_use]
    pub fn scaled_div(source: &Self, scale: f64, divisor: f64) -> Self {
        Self(ScheduleColumnRepr::ScaledDiv {
            source: source.shared_values(),
            scale,
            divisor,
        })
    }

    /// `(left[row] * left_scale) / divisor + (right[row] * right_scale) / divisor`.
    #[must_use]
    pub fn scaled_sum_div(
        left: &Self,
        left_scale: f64,
        right: &Self,
        right_scale: f64,
        divisor: f64,
    ) -> Self {
        debug_assert_eq!(
            left.len(),
            right.len(),
            "a ScaledSumDiv's operands are rows of one schedule and must have equal length"
        );
        Self(ScheduleColumnRepr::ScaledSumDiv {
            left: left.shared_values(),
            left_scale,
            right: right.shared_values(),
            right_scale,
            divisor,
        })
    }

    /// The materialized backing vector: shares a materialized column's `Arc`
    /// and materializes a derived column into a fresh one, which is what caps
    /// the derivation depth at one.
    fn shared_values(&self) -> Arc<Vec<f64>> {
        match &self.0 {
            ScheduleColumnRepr::Materialized(values) => Arc::clone(values),
            derived => Arc::new(derived.materialized()),
        }
    }

    /// The number of rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the column has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The row's value.
    ///
    /// # Panics
    /// Panics when `row` is out of range, like a slice index.
    #[inline]
    #[must_use]
    pub fn get(&self, row: usize) -> f64 {
        self.0.get(row)
    }

    /// Iterate the rows in order.
    #[must_use]
    pub fn iter(&self) -> ScheduleColumnIter<'_> {
        ScheduleColumnIter {
            column: self,
            front: 0,
            back: self.len(),
        }
    }

    /// Whether `self` and `other` share any backing value allocation by
    /// pointer: a materialized column's own vector, or a derived column's
    /// source vector(s). A constant holds no value vector and shares nothing.
    #[must_use]
    pub fn shares_storage_with(&self, other: &Self) -> bool {
        let ours = self.backing_allocations();
        let theirs = other.backing_allocations();
        ours.into_iter()
            .flatten()
            .any(|a| theirs.into_iter().flatten().any(|b| Arc::ptr_eq(a, b)))
    }

    /// The column's backing value allocations (at most two: a
    /// [`ScaledSumDiv`](ScheduleColumnRepr::ScaledSumDiv) has both operands).
    fn backing_allocations(&self) -> [Option<&Arc<Vec<f64>>>; 2] {
        match &self.0 {
            ScheduleColumnRepr::Materialized(values) => [Some(values), None],
            ScheduleColumnRepr::Scaled { source, .. }
            | ScheduleColumnRepr::ScaledDiv { source, .. } => [Some(source), None],
            ScheduleColumnRepr::ScaledSumDiv { left, right, .. } => [Some(left), Some(right)],
            ScheduleColumnRepr::Constant { .. } => [None, None],
        }
    }

    /// Materialize the rows into an owned vector.
    #[must_use]
    pub fn materialize(&self) -> Vec<f64> {
        self.0.materialized()
    }

    /// The backing allocation's capacity, or `None` for constant and derived
    /// columns, which hold no value vector of their own.
    #[must_use]
    pub fn capacity(&self) -> Option<usize> {
        match &self.0 {
            ScheduleColumnRepr::Materialized(values) => Some(values.capacity()),
            _ => None,
        }
    }

    /// Shrink a materialized column's backing allocation to its length.
    /// Constant and derived columns hold no value vector of their own and are
    /// unchanged.
    pub fn shrink_to_fit(&mut self) {
        if let ScheduleColumnRepr::Materialized(values) = &mut self.0 {
            Arc::make_mut(values).shrink_to_fit();
        }
    }

    /// A mutable view of the value vector, materializing a derived column on
    /// first use and detaching it from any shared clones (`Arc::make_mut`).
    fn materialized_mut(&mut self) -> &mut Vec<f64> {
        if !matches!(self.0, ScheduleColumnRepr::Materialized(_)) {
            self.0 = ScheduleColumnRepr::Materialized(Arc::new(self.0.materialized()));
        }
        match &mut self.0 {
            ScheduleColumnRepr::Materialized(values) => Arc::make_mut(values),
            // The column was replaced with a materialized one just above.
            _ => unreachable!("a derived column was materialized in place"),
        }
    }
}

impl ScheduleColumnRepr {
    /// The number of rows.
    fn len(&self) -> usize {
        match self {
            ScheduleColumnRepr::Materialized(values) => values.len(),
            ScheduleColumnRepr::Constant { len, .. } => *len,
            ScheduleColumnRepr::Scaled { source, .. }
            | ScheduleColumnRepr::ScaledDiv { source, .. } => source.len(),
            ScheduleColumnRepr::ScaledSumDiv { left, .. } => left.len(),
        }
    }

    /// The row's value, the one place each variant's arithmetic is written.
    #[inline]
    fn get(&self, row: usize) -> f64 {
        match self {
            ScheduleColumnRepr::Materialized(values) => values[row],
            ScheduleColumnRepr::Constant { value, len } => {
                assert!(
                    row < *len,
                    "index out of range for ScheduleColumn: index={row}, len={len}"
                );
                *value
            }
            ScheduleColumnRepr::Scaled { source, scale } => source[row] * scale,
            ScheduleColumnRepr::ScaledDiv {
                source,
                scale,
                divisor,
            } => (source[row] * scale) / divisor,
            ScheduleColumnRepr::ScaledSumDiv {
                left,
                left_scale,
                right,
                right_scale,
                divisor,
            } => (left[row] * left_scale) / divisor + (right[row] * right_scale) / divisor,
        }
    }

    /// The rows of a column as an owned vector.
    fn materialized(&self) -> Vec<f64> {
        match self {
            ScheduleColumnRepr::Materialized(values) => values.as_ref().clone(),
            ScheduleColumnRepr::Constant { value, len } => vec![*value; *len],
            derived => (0..derived.len()).map(|row| derived.get(row)).collect(),
        }
    }
}

impl PartialEq for ScheduleColumn {
    /// Value-wise equality in row order, the comparison the derived-column
    /// deduplication and the downstream schedule equality checks use.
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        if let (ScheduleColumnRepr::Materialized(a), ScheduleColumnRepr::Materialized(b)) =
            (&self.0, &other.0)
            && Arc::ptr_eq(a, b)
        {
            return true;
        }
        self.iter().eq(other.iter())
    }
}

/// The row iterator of a [`ScheduleColumn`], yielding each row's computed
/// value in order.
#[derive(Debug)]
pub struct ScheduleColumnIter<'a> {
    column: &'a ScheduleColumn,
    front: usize,
    back: usize,
}

impl Iterator for ScheduleColumnIter<'_> {
    type Item = f64;

    #[inline]
    fn next(&mut self) -> Option<f64> {
        if self.front < self.back {
            let value = self.column.get(self.front);
            self.front += 1;
            Some(value)
        } else {
            None
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.back - self.front;
        (len, Some(len))
    }
}

impl DoubleEndedIterator for ScheduleColumnIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<f64> {
        if self.front < self.back {
            self.back -= 1;
            Some(self.column.get(self.back))
        } else {
            None
        }
    }
}

impl ExactSizeIterator for ScheduleColumnIter<'_> {}

/// A [`ScheduleTimeSeries`]'s row timestamps, shared behind an `Arc` for the
/// same reason as [`ScheduleColumn`].
pub type ScheduleTimestamps = Arc<Vec<DateTime<FixedOffset>>>;

/// Error type for schedule CSV parsing and access operations.
#[derive(Debug, Error)]
pub enum ScheduleError {
    #[error("io error reading `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("schedule parse error: {0}")]
    Parse(String),
    #[error("schedule validation error: {0}")]
    Validation(String),
    #[error("required columns missing: {missing:?}")]
    MissingRequiredColumns { missing: Vec<String> },
    #[error("column not found: `{column}`")]
    ColumnNotFound { column: String },
    #[error("index out of range for `{column}`: index={index}, len={len}")]
    IndexOutOfRange {
        column: String,
        index: usize,
        len: usize,
    },
    #[error("schedule resampling error: {0}")]
    Resample(String),
    #[error("schedule coverage error: {0}")]
    Coverage(String),
}

/// Where a [`ScheduleTimeSeries`]'s timestamps came from, which decides how a
/// simulation time addresses a row.
///
/// Deliberately not `Default`: every construction site names its provenance,
/// so a series can never silently claim calendar addressing it does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTimestampOrigin {
    /// An index-only CSV (no time column), the generated default schedule, or
    /// a code-built test fixture: 365-day annual data addressed by calendar
    /// date (Jan 1 is row 0, Feb 29 shares Mar 1).
    SyntheticAnnual,
    /// A timestamped CSV whose rows carried naive local timestamps (no UTC
    /// offset), addressed by elapsed local standard-time seconds from the
    /// first row.
    ExplicitLocalNaive,
    /// A timestamped CSV whose rows carried explicit offsets (RFC 3339 or a
    /// numeric offset), addressed by elapsed UTC instant seconds from the
    /// first row.
    ExplicitOffsetAware,
}

/// How to aggregate values when downsampling a schedule column.
///
/// `Mean` is the safe default for rates, temperatures, and setpoints.
/// `Sum` should be used for energy or power-hour columns where the integral
/// must be preserved across the resampling boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColumnAggregation {
    Mean,
    Sum,
}

/// Resolves the schedule's occupancy column, shared by the environment (which
/// reads the column's values) and the unknown-schedule-column check (which
/// treats the column the environment reads as read).
///
/// Resolution order: the exact keys `occupants` then `occupancy`, then a
/// case-insensitive match on the first key starting with `occupan` (which
/// reads the parity and BEopt files' `Occupancy (Persons)`). Returns the
/// matched key with its column index.
#[must_use]
pub fn resolve_occupancy_column(column_index: &HashMap<String, usize>) -> Option<(String, usize)> {
    if let Some(&idx) = column_index.get("occupants") {
        return Some(("occupants".to_string(), idx));
    }
    if let Some(&idx) = column_index.get("occupancy") {
        return Some(("occupancy".to_string(), idx));
    }
    // Case-insensitive fallback: matches "Occupancy (Persons)" and similar variants.
    column_index
        .iter()
        .filter(|(key, _)| key.to_lowercase().starts_with("occupan"))
        .min_by(|(a, _), (b, _)| a.to_lowercase().cmp(&b.to_lowercase()))
        .map(|(key, &idx)| (key.clone(), idx))
}

/// Which schedule-file convention a CSV's columns follow, decided by its
/// occupancy column.
///
/// OS-HPXML-derived inputs name the occupancy column `occupants` or
/// `occupancy`; the BEopt/OCHRE event files name it `Occupancy (Persons)`
/// and resolve only through [`resolve_occupancy_column`]'s case-insensitive
/// fallback. The family decides the columns whose energy accounting differs
/// between the two conventions: OS-HPXML v1.12.0 models no microwave
/// appliance and its residual plug loads already carry the microwave energy,
/// while a BEopt/OCHRE-format input models the microwave separately. A file
/// with no occupancy column at all is treated as OS-HPXML-derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleFormatFamily {
    /// An OS-HPXML-derived schedule (the `occupants` column family).
    OsHpxml,
    /// A BEopt/OCHRE event schedule (the `Occupancy (Persons)` family).
    BeoptOchre,
}

/// Decides the schedule file's [`ScheduleFormatFamily`] from its headers.
#[must_use]
pub fn schedule_format_family(column_index: &HashMap<String, usize>) -> ScheduleFormatFamily {
    if column_index.contains_key("occupants") || column_index.contains_key("occupancy") {
        return ScheduleFormatFamily::OsHpxml;
    }
    if resolve_occupancy_column(column_index).is_some() {
        ScheduleFormatFamily::BeoptOchre
    } else {
        ScheduleFormatFamily::OsHpxml
    }
}

/// A shared release flag for a detached derived column's slot reservation.
///
/// The schedule keeps a clone of the lease while the slot is reserved for a
/// retained equipment box; the box holds a [`ScheduleColumnLeaseGuard`] whose
/// drop marks the reservation released so a later allocation may reclaim it.
#[derive(Debug, Clone, Default)]
pub struct ScheduleColumnLease {
    released: Arc<AtomicBool>,
}

impl ScheduleColumnLease {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A guard whose drop marks this lease released.
    #[must_use]
    pub fn guard(&self) -> ScheduleColumnLeaseGuard {
        ScheduleColumnLeaseGuard {
            released: Arc::clone(&self.released),
        }
    }

    fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    fn shares_release_flag(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.released, &other.released)
    }
}

/// Releases a detached schedule-column reservation when the equipment box
/// carrying the detached columns is dropped without rejoining.
#[derive(Debug)]
pub struct ScheduleColumnLeaseGuard {
    released: Arc<AtomicBool>,
}

impl Drop for ScheduleColumnLeaseGuard {
    fn drop(&mut self) {
        self.released.store(true, Ordering::Release);
    }
}

/// A derived column detached from a live schedule alongside retained
/// equipment: its original index, name, values, and aggregation. Restoring it
/// either reclaims the original slot or allocates a replacement slot and
/// reports the remap so the equipment can update its `ColumnRef` indices.
#[derive(Debug, Clone)]
pub struct DetachedScheduleColumn {
    col_idx: usize,
    name: String,
    column: ScheduleColumn,
    aggregation: ColumnAggregation,
    /// The reservation this exact detached value owns, if it was removed
    /// from the schedule rather than copied while a sibling kept it live.
    reservation: Option<ScheduleColumnLease>,
}

impl DetachedScheduleColumn {
    /// The schedule column index the detached equipment was configured with.
    #[must_use]
    pub fn col_idx(&self) -> usize {
        self.col_idx
    }
}

#[derive(Debug, Clone)]
struct ScheduleColumnReservation {
    index: usize,
    lease: ScheduleColumnLease,
}

/// Per-slot lifecycle state for [`ScheduleTimeSeries`] columns.
///
/// Base columns (parsed CSV, generated, copied) are fixed for the schedule's
/// lifetime. Derived columns allocated through
/// [`ScheduleTimeSeries::append_derived_column_lazy`] are reclaimable: retiring
/// one clears its slot and pushes the index onto a free list, and the next
/// derived allocation reuses a free slot before growing the column vectors.
/// Retired trailing slots are dropped; interior slots stay parked until a
/// later derived allocation reuses them. No live column index is ever shifted,
/// so `ColumnRef` indices held by surviving equipment remain valid.
///
/// A derived column removed together with equipment that may return through
/// the trait-object roster API is detached with a slot reservation tied to a
/// [`ScheduleColumnLease`]. The reservation keeps that index available for the
/// returning equipment until its box is dropped or rejoins; detached trailing
/// slots may still be trimmed because the reservation preserves the index.
#[derive(Debug, Clone, Default)]
pub struct ScheduleColumnLifecycle {
    slots: Vec<ScheduleColumnSlot>,
    free: Vec<usize>,
    reservations: Vec<ScheduleColumnReservation>,
}

impl PartialEq for ScheduleColumnLifecycle {
    fn eq(&self, other: &Self) -> bool {
        self.slots == other.slots
            && self.free == other.free
            && self.reservations.len() == other.reservations.len()
            && self
                .reservations
                .iter()
                .zip(&other.reservations)
                .all(|(left, right)| {
                    left.index == right.index
                        && left.lease.is_released() == right.lease.is_released()
                })
    }
}

impl Eq for ScheduleColumnLifecycle {}

impl ScheduleColumnLifecycle {
    fn has_unreleased_reservation(&self, index: usize) -> bool {
        self.reservations
            .iter()
            .any(|reservation| reservation.index == index && !reservation.lease.is_released())
    }

    /// Drop reservations whose retaining box was dropped, keeping their
    /// interior slots reclaimable. Reservations whose trailing slot was
    /// trimmed need no cleanup beyond removal.
    fn prune_released(&mut self) {
        self.reservations
            .retain(|reservation| !reservation.lease.is_released());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleColumnSlot {
    Base,
    Derived,
    Retired,
}

/// Column-major schedule time series.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleTimeSeries {
    pub timestamps: ScheduleTimestamps,
    pub column_names: Vec<String>,
    pub columns: Vec<ScheduleColumn>, // outer index = column, inner index = timestep
    pub column_index: HashMap<String, usize>,
    pub source_step_secs: u32,
    /// Per-column aggregation strategy used when downsampling.
    /// Parallel to `column_names`; defaults to `Mean` for all columns.
    pub column_aggregations: Vec<ColumnAggregation>,
    /// Where the timestamps came from, which decides how a simulation time
    /// addresses a row.
    pub timestamp_origin: ScheduleTimestampOrigin,
    /// Stable-slot ownership for derived columns: which slots are fixed base
    /// columns, active derived columns, or retired slots waiting for reuse.
    pub column_lifecycle: ScheduleColumnLifecycle,
}

impl ScheduleTimeSeries {
    /// Keep the lifecycle parallel to the column vectors even when a caller
    /// constructs a `ScheduleTimeSeries` with `Default::default()` lifecycle
    /// metadata (every pre-existing column is then treated as a base column).
    fn sync_column_lifecycle(&mut self) {
        self.column_lifecycle.prune_released();
        let columns_len = self.columns.len();
        if self.column_lifecycle.slots.len() < columns_len {
            self.column_lifecycle
                .slots
                .resize(columns_len, ScheduleColumnSlot::Base);
        } else if self.column_lifecycle.slots.len() > columns_len {
            self.column_lifecycle.slots.truncate(columns_len);
        }
        self.trim_trailing_retired_slots();
        self.column_lifecycle.free.clear();
        for (idx, slot) in self.column_lifecycle.slots.iter().enumerate() {
            if *slot == ScheduleColumnSlot::Retired
                && !self.column_lifecycle.has_unreleased_reservation(idx)
            {
                self.column_lifecycle.free.push(idx);
            }
        }
    }

    fn trim_trailing_retired_slots(&mut self) {
        while matches!(
            self.column_lifecycle.slots.last(),
            Some(ScheduleColumnSlot::Retired)
        ) {
            self.column_lifecycle.slots.pop();
            self.columns.pop();
            self.column_names.pop();
            self.column_aggregations.pop();
        }
    }

    /// Push a blank retired slot at the end while a detached equipment box
    /// still reserves that trailing index. The reservation keeps the slot out
    /// of the free list until the box returns or is dropped.
    fn materialize_reserved_slots_ahead(&mut self) {
        while self
            .column_lifecycle
            .has_unreleased_reservation(self.columns.len())
        {
            self.columns
                .push(ScheduleColumn::constant(0.0, self.timestamps.len()));
            self.column_names.push(String::new());
            self.column_aggregations.push(ColumnAggregation::Mean);
            self.column_lifecycle
                .slots
                .push(ScheduleColumnSlot::Retired);
        }
    }

    /// Whether `col_idx` is an active derived column managed by the schedule's
    /// stable-slot lifecycle (as opposed to a base column or a retired slot).
    #[must_use]
    pub fn is_managed_derived_column(&self, col_idx: usize) -> bool {
        self.column_lifecycle.slots.get(col_idx) == Some(&ScheduleColumnSlot::Derived)
    }

    /// Retire a derived column and make its slot available to the next
    /// derived allocation without renumbering any surviving column.
    ///
    /// Returns `false` for a base column, an out-of-range index, or a column
    /// already retired. A retired slot is cleared to a constant zero column and
    /// removed from `column_names`/`column_index` (its name slot becomes empty);
    /// if the slot is at the tail of the column vectors it is dropped
    /// immediately, otherwise it stays parked on the free list for reuse.
    pub fn retire_derived_column(&mut self, col_idx: usize) -> bool {
        self.take_derived_column(col_idx).is_some()
    }

    fn detached_column_at(&self, col_idx: usize) -> Option<DetachedScheduleColumn> {
        (self.column_lifecycle.slots.get(col_idx) == Some(&ScheduleColumnSlot::Derived)).then(
            || DetachedScheduleColumn {
                col_idx,
                name: self.column_names[col_idx].clone(),
                column: self.columns[col_idx].clone(),
                aggregation: self
                    .column_aggregations
                    .get(col_idx)
                    .copied()
                    .unwrap_or(ColumnAggregation::Mean),
                reservation: None,
            },
        )
    }

    /// Copy a derived column for a retained equipment box while leaving the
    /// original active for surviving referrers. The copy carries no slot
    /// reservation: restoration reuses the original only when it is free,
    /// and otherwise relocates and remaps the returning equipment.
    #[must_use]
    pub fn copy_derived_column(&self, col_idx: usize) -> Option<DetachedScheduleColumn> {
        self.detached_column_at(col_idx)
    }

    /// Detach a derived column without reserving its slot: the slot becomes
    /// available to the next derived allocation immediately, while the
    /// caller keeps the removed column's values for a returned equipment box.
    pub fn take_derived_column(&mut self, col_idx: usize) -> Option<DetachedScheduleColumn> {
        self.sync_column_lifecycle();
        let detached = self.detached_column_at(col_idx)?;
        let name = &detached.name;
        if !name.is_empty() && self.column_index.get(name) == Some(&col_idx) {
            self.column_index.remove(name);
        }
        self.columns[col_idx] = ScheduleColumn::constant(0.0, self.timestamps.len());
        self.column_names[col_idx].clear();
        self.column_aggregations[col_idx] = ColumnAggregation::Mean;
        self.column_lifecycle.slots[col_idx] = ScheduleColumnSlot::Retired;
        self.sync_column_lifecycle();
        Some(detached)
    }

    /// Detach a derived column while reserving its original index until the
    /// returned equipment box either rejoins or is dropped.
    pub fn detach_derived_column(
        &mut self,
        col_idx: usize,
        lease: &ScheduleColumnLease,
    ) -> Option<DetachedScheduleColumn> {
        let mut detached = self.take_derived_column(col_idx)?;
        detached.reservation = Some(lease.clone());
        self.column_lifecycle
            .reservations
            .push(ScheduleColumnReservation {
                index: col_idx,
                lease: lease.clone(),
            });
        self.column_lifecycle.free.retain(|&idx| idx != col_idx);
        Some(detached)
    }

    /// Restore a detached derived column, reusing its original index when that
    /// slot is free and relocating it otherwise. Returns the restore index;
    /// a changed index requires the caller to remap the equipment's
    /// `ColumnRef` indices. A name still held by a live column receives the
    /// same deterministic derived suffix `append_derived_column_lazy` uses.
    pub fn restore_detached_column(
        &mut self,
        detached: DetachedScheduleColumn,
    ) -> Result<usize, ScheduleError> {
        if detached.column.len() != self.timestamps.len() {
            return Err(ScheduleError::Coverage(format!(
                "detached column '{}' has {} values but schedule has {} timesteps",
                detached.name,
                detached.column.len(),
                self.timestamps.len()
            )));
        }
        self.sync_column_lifecycle();
        let original = detached.col_idx;
        let owns_reservation = |reservation: &ScheduleColumnReservation| {
            detached.reservation.as_ref().is_some_and(|lease| {
                reservation.index == original && lease.shares_release_flag(&reservation.lease)
            })
        };
        let reserved_by_another = self
            .column_lifecycle
            .reservations
            .iter()
            .any(|reservation| {
                reservation.index == original
                    && !reservation.lease.is_released()
                    && !owns_reservation(reservation)
            });
        let original_available = !reserved_by_another
            && match self.column_lifecycle.slots.get(original) {
                Some(ScheduleColumnSlot::Retired) => true,
                Some(ScheduleColumnSlot::Base | ScheduleColumnSlot::Derived) => false,
                None => original >= self.columns.len(),
            };
        self.column_lifecycle
            .reservations
            .retain(|reservation| !owns_reservation(reservation));
        let target = if original_available {
            while self.columns.len() < original {
                let index = self.columns.len();
                self.columns
                    .push(ScheduleColumn::constant(0.0, self.timestamps.len()));
                self.column_names.push(String::new());
                self.column_aggregations.push(ColumnAggregation::Mean);
                self.column_lifecycle
                    .slots
                    .push(ScheduleColumnSlot::Retired);
                if !self.column_lifecycle.has_unreleased_reservation(index) {
                    self.column_lifecycle.free.push(index);
                }
            }
            if original < self.columns.len() {
                self.column_lifecycle.free.retain(|&idx| idx != original);
            }
            original
        } else if let Some(index) = self.column_lifecycle.free.pop() {
            index
        } else {
            self.materialize_reserved_slots_ahead();
            self.columns.len()
        };

        let base_name = if detached.name.is_empty() {
            format!("restored_column_{original}")
        } else {
            detached.name
        };
        let mut name = base_name.clone();
        let mut suffix = 1usize;
        while self.column_index.contains_key(&name) {
            name = format!("{base_name}__derived_{suffix}");
            suffix = suffix.saturating_add(1);
        }

        if target < self.columns.len() {
            debug_assert_eq!(
                self.column_lifecycle.slots.get(target),
                Some(&ScheduleColumnSlot::Retired),
                "restoring a detached column targets a retired slot"
            );
            self.columns[target] = detached.column;
            self.column_names[target] = name.clone();
            self.column_aggregations[target] = detached.aggregation;
            self.column_lifecycle.slots[target] = ScheduleColumnSlot::Derived;
        } else {
            debug_assert_eq!(target, self.columns.len());
            self.columns.push(detached.column);
            self.column_names.push(name.clone());
            self.column_aggregations.push(detached.aggregation);
            self.column_lifecycle
                .slots
                .push(ScheduleColumnSlot::Derived);
        }
        self.column_index.insert(name, target);
        Ok(target)
    }

    /// Returns the number of timesteps.
    #[must_use]
    pub fn len(&self) -> usize {
        self.timestamps.len()
    }

    /// Returns true if there are no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timestamps.is_empty()
    }

    /// A conservative estimate of the bytes retained by this schedule,
    /// including its timestamps, column storage, names, index, aggregation
    /// and lifecycle metadata. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, hash_map_bytes, mul, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(
            bytes,
            mul(
                self.timestamps.capacity(),
                std::mem::size_of::<DateTime<FixedOffset>>(),
            ),
        );
        bytes = add(bytes, vec_bytes(&self.columns));
        for column in &self.columns {
            for values in column.backing_allocations().into_iter().flatten() {
                bytes = add(bytes, mul(values.capacity(), std::mem::size_of::<f64>()));
            }
        }
        bytes = add(bytes, vec_bytes(&self.column_names));
        for name in &self.column_names {
            bytes = add(bytes, string_bytes(name));
        }
        bytes = add(bytes, hash_map_bytes(&self.column_index));
        for key in self.column_index.keys() {
            bytes = add(bytes, string_bytes(key));
        }
        bytes = add(bytes, vec_bytes(&self.column_aggregations));
        bytes = add(bytes, vec_bytes(&self.column_lifecycle.slots));
        bytes = add(bytes, vec_bytes(&self.column_lifecycle.free));
        bytes = add(bytes, vec_bytes(&self.column_lifecycle.reservations));
        bytes
    }

    /// Whether the rows carry explicit timestamps (a timestamped CSV) rather
    /// than synthetic 365-day annual ones.
    #[must_use]
    pub fn has_explicit_timestamps(&self) -> bool {
        !matches!(
            self.timestamp_origin,
            ScheduleTimestampOrigin::SyntheticAnnual
        )
    }

    /// The single-source-of-truth coverage check for an explicitly
    /// timestamped table: `Some(warning)` when the half-open run span
    /// `[local_start, local_end)` is not fully covered by the table's own
    /// half-open span `[first, last + source_step_secs)`.
    ///
    /// Returns `None` for a synthetic annual table (its rows are addressed by
    /// calendar date, so it always covers a run of any span), an empty table,
    /// or a run span that is not positive. `ExplicitOffsetAware` compares the
    /// ranges as true UTC instants; `ExplicitLocalNaive` compares their local
    /// wall-clock parts, immune to a ResStock `WeatherMeta` `0.0` placeholder
    /// offset. A mathematical end beyond the timestamp type's range covers
    /// every representable run end and is written symbolically in a warning.
    /// The warning names both half-open ranges and, when the run's
    /// year differs from the table's, notes the leap-year day drift; an
    /// `ExplicitOffsetAware` table whose first wall clock matches the run
    /// start but whose offset differs also carries an offset-mismatch hint.
    #[must_use]
    pub fn coverage_warning(
        &self,
        local_start: DateTime<FixedOffset>,
        local_end: DateTime<FixedOffset>,
    ) -> Option<hares_types::Warning> {
        if !self.has_explicit_timestamps() {
            return None;
        }
        if local_end <= local_start {
            return None;
        }
        let first = *self.timestamps.first()?;
        let last = *self.timestamps.last()?;
        let source_step = Duration::seconds(i64::from(self.source_step_secs));

        let offset_mismatch = self.timestamp_origin == ScheduleTimestampOrigin::ExplicitOffsetAware
            && local_start.naive_local() == first.naive_local()
            && local_start.offset() != first.offset();

        let (
            req_start,
            req_end,
            sched_start,
            sched_end,
            sim_year,
            sched_year,
            missing_start,
            missing_end,
        ) = match self.timestamp_origin {
            ScheduleTimestampOrigin::SyntheticAnnual => return None,
            ScheduleTimestampOrigin::ExplicitOffsetAware => {
                let end_exclusive = last.checked_add_signed(source_step);
                let missing_start = local_start < first;
                let missing_end = end_exclusive.is_some_and(|end| local_end > end);
                if !missing_start && !missing_end {
                    return None;
                }
                let sched_end = end_exclusive.map_or_else(
                    || format!("{last} + {}s", self.source_step_secs),
                    |end| end.to_string(),
                );
                (
                    local_start.to_string(),
                    local_end.to_string(),
                    first.to_string(),
                    sched_end,
                    local_start.year(),
                    first.year(),
                    missing_start,
                    missing_end,
                )
            }
            ScheduleTimestampOrigin::ExplicitLocalNaive => {
                let (ls, le) = (local_start.naive_local(), local_end.naive_local());
                let fs = first.naive_local();
                let end_exclusive = last.naive_local().checked_add_signed(source_step);
                let missing_start = ls < fs;
                let missing_end = end_exclusive.is_some_and(|end| le > end);
                if !missing_start && !missing_end {
                    return None;
                }
                let sched_end = end_exclusive.map_or_else(
                    || format!("{} + {}s", last.naive_local(), self.source_step_secs),
                    |end| end.to_string(),
                );
                (
                    ls.to_string(),
                    le.to_string(),
                    fs.to_string(),
                    sched_end,
                    ls.year(),
                    fs.year(),
                    missing_start,
                    missing_end,
                )
            }
        };

        let mut gaps = Vec::with_capacity(2);
        if missing_start {
            gaps.push(format!(
                "missing start coverage: [{req_start}, {sched_start})"
            ));
        }
        if missing_end {
            gaps.push(format!("missing end coverage: [{sched_end}, {req_end})"));
        }
        let mut message = gaps.join("; ");
        message.push_str("; ");
        message.push_str(&format!(
            "the schedule covers [{sched_start}, {sched_end}) but the run needs \
             [{req_start}, {req_end}); the schedule is addressed cyclically from its first \
             timestamp, so elapsed time past its span wraps to its start"
        ));
        if sim_year != sched_year {
            message.push_str(&format!(
                "; the run's year {sim_year} differs from the schedule's year {sched_year}, \
                 so a leap year drifts the alignment by a day"
            ));
        }
        if offset_mismatch {
            message.push_str(
                "; the run's start was anchored to the site's standard UTC offset while the \
                 CSV's first timestamp carries a different offset",
            );
        }
        Some(hares_types::Warning::new("schedule", message))
    }

    /// Get a scalar schedule value by column name and timestep index.
    pub fn get_value(
        &self,
        column_name: &str,
        timestep_index: usize,
    ) -> Result<f64, ScheduleError> {
        let normalized = normalize_column_name(column_name);
        let &col_idx =
            self.column_index
                .get(&normalized)
                .ok_or_else(|| ScheduleError::ColumnNotFound {
                    column: normalized.clone(),
                })?;

        let col = &self.columns[col_idx];
        if timestep_index >= col.len() {
            return Err(ScheduleError::IndexOutOfRange {
                column: normalized,
                index: timestep_index,
                len: col.len(),
            });
        }

        Ok(col.get(timestep_index))
    }

    /// Append a new column to the schedule. The data length must match `self.len()`.
    pub fn add_column(
        &mut self,
        name: &str,
        data: Vec<f64>,
        aggregation: ColumnAggregation,
    ) -> Result<(), ScheduleError> {
        self.add_column_shared(name, ScheduleColumn::from_values(data), aggregation)
    }

    /// Append an existing [`ScheduleColumn`] without copying its values.
    /// Used when a new column is a copy of an existing
    /// one (the basement-lighting copy of `lighting_interior`): the two
    /// columns share their values by pointer until one is detached.
    ///
    /// The data length must match `self.len()`.
    pub fn add_column_shared(
        &mut self,
        name: &str,
        data: ScheduleColumn,
        aggregation: ColumnAggregation,
    ) -> Result<(), ScheduleError> {
        self.sync_column_lifecycle();
        if data.len() != self.timestamps.len() {
            return Err(ScheduleError::Coverage(format!(
                "column '{}' has {} values but schedule has {} timesteps",
                name,
                data.len(),
                self.timestamps.len()
            )));
        }
        let normalized = normalize_column_name(name);
        if self.column_index.contains_key(&normalized) {
            return Err(ScheduleError::Validation(format!(
                "column '{}' already exists",
                normalized
            )));
        }
        self.materialize_reserved_slots_ahead();
        let idx = self.columns.len();
        self.columns.push(data);
        self.column_names.push(normalized.clone());
        self.column_index.insert(normalized, idx);
        self.column_aggregations.push(aggregation);
        self.column_lifecycle.slots.push(ScheduleColumnSlot::Base);
        Ok(())
    }

    /// A mutable view of one column, detaching it from any shared clones
    /// (`Arc::make_mut`) on first use. `None` when the index is out of
    /// range.
    pub fn column_mut(&mut self, col_idx: usize) -> Option<&mut Vec<f64>> {
        self.columns
            .get_mut(col_idx)
            .map(ScheduleColumn::materialized_mut)
    }

    /// Append a derived column and return its column index.
    ///
    /// If `name` already exists with identical values and aggregation, the existing
    /// index is returned. If the name exists with different data, a suffixed name is used.
    pub fn append_derived_column(
        &mut self,
        name: &str,
        data: Vec<f64>,
        aggregation: ColumnAggregation,
    ) -> Result<usize, ScheduleError> {
        self.append_derived_column_lazy(name, ScheduleColumn::from_values(data), aggregation)
    }

    /// Append a derived [`ScheduleColumn`] and return its column index, sharing
    /// a lazy column's storage rather than materializing it.
    ///
    /// If `name` already exists with identical values and aggregation, the existing
    /// index is returned. If the name exists with different data, a suffixed name is used.
    pub fn append_derived_column_lazy(
        &mut self,
        name: &str,
        data: ScheduleColumn,
        aggregation: ColumnAggregation,
    ) -> Result<usize, ScheduleError> {
        self.sync_column_lifecycle();
        if data.len() != self.timestamps.len() {
            return Err(ScheduleError::Coverage(format!(
                "column '{}' has {} values but schedule has {} timesteps",
                name,
                data.len(),
                self.timestamps.len()
            )));
        }

        let normalized = normalize_column_name(name);
        if let Some(&existing_idx) = self.column_index.get(&normalized)
            && self
                .columns
                .get(existing_idx)
                .is_some_and(|existing| *existing == data)
            && self.column_aggregations.get(existing_idx) == Some(&aggregation)
        {
            return Ok(existing_idx);
        }

        let mut candidate = normalized.clone();
        let mut suffix = 1usize;
        while self.column_index.contains_key(&candidate) {
            candidate = format!("{normalized}__derived_{suffix}");
            suffix = suffix.saturating_add(1);
        }

        let idx = if let Some(idx) = self.column_lifecycle.free.pop() {
            debug_assert_eq!(
                self.column_lifecycle.slots.get(idx),
                Some(&ScheduleColumnSlot::Retired),
                "the free list only holds retired column slots"
            );
            self.columns[idx] = data;
            self.column_names[idx] = candidate.clone();
            self.column_aggregations[idx] = aggregation;
            self.column_lifecycle.slots[idx] = ScheduleColumnSlot::Derived;
            idx
        } else {
            self.materialize_reserved_slots_ahead();
            let idx = self.columns.len();
            self.columns.push(data);
            self.column_names.push(candidate.clone());
            self.column_aggregations.push(aggregation);
            self.column_lifecycle
                .slots
                .push(ScheduleColumnSlot::Derived);
            idx
        };
        self.column_index.insert(candidate, idx);
        Ok(idx)
    }

    /// Resample to `target_step_secs`.
    ///
    /// - **Upsampling** (`target_step_secs < source_step_secs`): zero-order hold -- each source
    ///   value stands for the sub-steps it covers. The series holds its
    ///   source-resolution rows (the readers index by division) unless a
    ///   stamp is unaligned to its own step, which materialises the expanded
    ///   rows; see the guard in the body.
    /// - **Downsampling** (`target_step_secs > source_step_secs`): groups of consecutive source
    ///   values are reduced per [`ColumnAggregation`]: averaged for `Mean` columns, summed for
    ///   `Sum` columns.
    /// - **No-op** (`target_step_secs == source_step_secs`): returns a clone.
    ///
    /// In both cases `target_step_secs` must be an integer multiple (or divisor) of
    /// `source_step_secs`. Downsampling an explicitly timestamped table also requires a
    /// whole number of groups, so an incomplete final group is rejected rather than silently
    /// discarded. Synthetic annual tables retain their inclusive-end downsampling behavior.
    pub fn resample(&self, target_step_secs: u32) -> Result<ScheduleTimeSeries, ScheduleError> {
        if target_step_secs == 0 {
            return Err(ScheduleError::Resample(
                "target_step_secs must be > 0".to_string(),
            ));
        }

        if target_step_secs == self.source_step_secs {
            return Ok(self.clone());
        }

        if target_step_secs < self.source_step_secs {
            // Upsampling: target is finer than source -- zero-order hold.
            if !self.source_step_secs.is_multiple_of(target_step_secs) {
                return Err(ScheduleError::Resample(format!(
                    "incompatible timestep: source_step_secs ({}) is not an integer multiple of target_step_secs ({target_step_secs})",
                    self.source_step_secs
                )));
            }

            let repeat = (self.source_step_secs / target_step_secs) as usize;

            // The upsample does not materialise an expanded copy. The readers
            // address the rows by division (the environment's
            // `compute_schedule_idx` divides the sim grid's per-step row by
            // the expansion), so the series holds its source-resolution rows
            // and the zero-order hold the readers see is unchanged: each
            // source value stands for the `repeat` sub-steps its row covers.
            //
            // The hold is exact only while every row's sub-steps stay inside
            // the row timestamp's civil hour: the unavailable-period flags
            // and the generated occupancy columns read hour-of-day (and the
            // day ordinal, which only changes with the hour) from the row
            // timestamps, and a sub-step spilling into the next hour would
            // read a different hour than this row's value stands for.
            // Stamps aligned to their own step -- the shipped fixtures,
            // ResStock, OCHRE and the generated schedules -- never spill; a
            // stamp that does cannot hold its per-sub-step values in one row
            // and falls through to the materialised expansion, the
            // pre-change behaviour, exactly. The nanoseconds are the row
            // timestamp's own and constant across its sub-steps, so the
            // whole-second sum decides the hour boundary.
            let hour_uniform = self.timestamps.iter().all(|ts| {
                i64::from(ts.minute()) * 60
                    + i64::from(ts.second())
                    + i64::from(target_step_secs) * (repeat as i64 - 1)
                    < 3600
            });

            if hour_uniform {
                return Ok(ScheduleTimeSeries {
                    timestamps: self.timestamps.clone(),
                    column_names: self.column_names.clone(),
                    columns: self.columns.clone(),
                    column_index: self.column_index.clone(),
                    source_step_secs: self.source_step_secs,
                    column_aggregations: self.column_aggregations.clone(),
                    timestamp_origin: self.timestamp_origin,
                    column_lifecycle: self.column_lifecycle.clone(),
                });
            }

            let step = Duration::seconds(i64::from(target_step_secs));

            let mut timestamps = Vec::with_capacity(self.timestamps.len() * repeat);
            for &ts in self.timestamps.iter() {
                for i in 0..repeat {
                    timestamps.push(ts + step * i as i32);
                }
            }

            let mut columns = Vec::with_capacity(self.columns.len());
            for col in &self.columns {
                let mut out = Vec::with_capacity(col.len() * repeat);
                for value in col.iter() {
                    out.extend(std::iter::repeat_n(value, repeat));
                }
                columns.push(ScheduleColumn::from_values(out));
            }

            Ok(ScheduleTimeSeries {
                timestamps: Arc::new(timestamps),
                column_names: self.column_names.clone(),
                columns,
                column_index: self.column_index.clone(),
                source_step_secs: target_step_secs,
                column_aggregations: self.column_aggregations.clone(),
                timestamp_origin: self.timestamp_origin,
                column_lifecycle: self.column_lifecycle.clone(),
            })
        } else {
            // Downsampling: target is coarser than source -- aggregate groups.
            if !target_step_secs.is_multiple_of(self.source_step_secs) {
                return Err(ScheduleError::Resample(format!(
                    "incompatible timestep: target_step_secs ({target_step_secs}) is not an integer multiple of source_step_secs ({})",
                    self.source_step_secs
                )));
            }

            let factor = (target_step_secs / self.source_step_secs) as usize;
            let out_len = self.timestamps.len() / factor;

            if out_len == 0 {
                return Err(ScheduleError::Resample(format!(
                    "downsampling by factor {factor} would produce an empty series (source length {})",
                    self.timestamps.len()
                )));
            }
            if self.has_explicit_timestamps() && !self.timestamps.len().is_multiple_of(factor) {
                return Err(ScheduleError::Resample(format!(
                    "downsampling {} source rows to a {target_step_secs}s step would discard \
                     the incomplete final group; the source row count must be divisible by the \
                     downsampling factor {factor}",
                    self.timestamps.len()
                )));
            }

            // Take every `factor`-th timestamp (the first of each group).
            let timestamps: Vec<DateTime<FixedOffset>> = self
                .timestamps
                .chunks(factor)
                .take(out_len)
                .map(|chunk| chunk[0])
                .collect();

            let mut columns = Vec::with_capacity(self.columns.len());
            for (col, &agg) in self.columns.iter().zip(self.column_aggregations.iter()) {
                let mut out = Vec::with_capacity(out_len);
                let mut rows = col.iter();
                for _ in 0..out_len {
                    let mut sum = 0.0;
                    let mut count = 0usize;
                    for _ in 0..factor {
                        if let Some(value) = rows.next() {
                            sum += value;
                            count += 1;
                        }
                    }
                    out.push(match agg {
                        ColumnAggregation::Mean => sum / count as f64,
                        ColumnAggregation::Sum => sum,
                    });
                }
                columns.push(ScheduleColumn::from_values(out));
            }

            Ok(ScheduleTimeSeries {
                timestamps: Arc::new(timestamps),
                column_names: self.column_names.clone(),
                columns,
                column_index: self.column_index.clone(),
                source_step_secs: target_step_secs,
                column_aggregations: self.column_aggregations.clone(),
                timestamp_origin: self.timestamp_origin,
                column_lifecycle: self.column_lifecycle.clone(),
            })
        }
    }
}

/// Parse schedule CSV into a column-major time series.
///
/// `required_columns` are validated after normalization.
///
/// If `coverage_period` is provided, the parsed schedule must fully cover
/// `[simulation_start, simulation_end)`.
pub fn parse_schedule_csv<P: AsRef<Path>>(
    path: P,
    required_columns: &[&str],
    weather_meta: Option<&WeatherMeta>,
    coverage_period: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
) -> Result<ScheduleTimeSeries, ScheduleError> {
    let path_ref = path.as_ref();
    let contents = fs::read_to_string(path_ref).map_err(|source| ScheduleError::Io {
        path: path_ref.display().to_string(),
        source,
    })?;

    parse_schedule_csv_str(&contents, required_columns, weather_meta, coverage_period)
}

pub(crate) fn parse_schedule_csv_str(
    contents: &str,
    required_columns: &[&str],
    weather_meta: Option<&WeatherMeta>,
    coverage_period: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
) -> Result<ScheduleTimeSeries, ScheduleError> {
    crate::parse_counts::bump_schedule();
    let (contents, mut reader) = csv_record_reader(contents);
    let lines = PhysicalLineIndex::new(contents.as_bytes());
    let mut record = csv::StringRecord::new();

    // The first non-blank record is the header.
    if next_record_span(&mut reader, &mut record, contents)
        .map_err(|err| csv_parse_error(err, &lines))?
        .is_none()
    {
        return Err(ScheduleError::Parse("schedule CSV is empty".to_string()));
    }
    let headers: Vec<String> = record.iter().map(str::to_string).collect();
    if headers.is_empty() {
        return Err(ScheduleError::Parse(
            "schedule CSV header has no columns".to_string(),
        ));
    }

    let time_col_idx = detect_time_column(&headers);
    let is_index_based = time_col_idx.is_none();

    // The time-column contract: a header naming a time column under any
    // other spelling is a contract error naming the accepted names, not a
    // data column.
    for (idx, header) in headers.iter().enumerate() {
        if Some(idx) == time_col_idx {
            continue;
        }
        if time_like_header(header) {
            return Err(ScheduleError::Parse(format!(
                "schedule CSV header `{header}` names a time column; the accepted \
                 time-column names are `timestamp` and `time` (case-insensitive), \
                 and a file with no time column is indexed by row order"
            )));
        }
    }

    if !is_index_based && headers.len() < 2 {
        return Err(ScheduleError::Parse(
            "schedule CSV must contain at least one time column and one data column".to_string(),
        ));
    }

    let fallback_offset = weather_meta
        .map(weather_timezone_offset)
        .transpose()?
        .flatten();

    let mut data_column_names = Vec::new();
    let mut source_col_indices = Vec::new();
    for (idx, header) in headers.iter().enumerate() {
        if Some(idx) == time_col_idx {
            continue;
        }
        data_column_names.push(normalize_column_name(header));
        source_col_indices.push(idx);
    }

    let mut missing_required = Vec::new();
    for required in required_columns {
        let normalized = normalize_column_name(required);
        if !data_column_names.iter().any(|name| name == &normalized) {
            missing_required.push(normalized);
        }
    }
    if !missing_required.is_empty() {
        return Err(ScheduleError::MissingRequiredColumns {
            missing: missing_required,
        });
    }

    // The thermostat setpoint columns are degrees Fahrenheit:
    // OpenStudio-HPXML's detailed-schedule convention ("Detailed Schedule
    // Inputs", converted in `schedules.rb:1465-1484`; OCHRE converts the
    // same columns from Fahrenheit at its own schedule load,
    // `vendors/OCHRE/ochre/utils/schedule.py:408-427`). Every value of such
    // a column converts to Celsius exactly once, here at the parse, so
    // every reader downstream (the injection, the per-step schedule domain,
    // any aggregation) reads one column of one unit.
    let fahrenheit_columns: Vec<bool> = data_column_names
        .iter()
        .map(|name| crate::schedule_resolve::column_read_in_fahrenheit(name))
        .collect();
    for (idx, converted) in fahrenheit_columns.iter().enumerate() {
        if *converted {
            tracing::debug!(
                column = %data_column_names[idx],
                unit = "degF -> degC",
                "schedule setpoint column read in degrees Fahrenheit, converted to Celsius at the parse",
            );
        }
    }

    // Pre-size the row vectors from the post-BOM newline count: the CSV
    // reader's rows are close to one per line, and a quoted multiline field
    // only makes this an overestimate (the columns are shrunk to their exact
    // length before they are shared).
    let est_rows = contents
        .as_bytes()
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        .saturating_sub(1);
    let mut timestamps = if time_col_idx.is_some() {
        Vec::with_capacity(est_rows)
    } else {
        Vec::new()
    };
    let mut columns: Vec<Vec<f64>> = (0..data_column_names.len())
        .map(|_| Vec::with_capacity(est_rows))
        .collect();
    // Whether any timestamped row carried an explicit offset, and whether any
    // was naive: a file that mixes the two is rejected before cadence
    // inference, because the two conventions are addressed differently.
    let mut saw_offset = false;
    let mut saw_naive = false;

    while let Some((start, end)) = next_record_span(&mut reader, &mut record, contents)
        .map_err(|err| csv_parse_error(err, &lines))?
    {
        let row = lines.line_at(start as u64);
        if ends_inside_unterminated_quote(contents, start, end) {
            return Err(ScheduleError::Parse(format!(
                "row {row}: unterminated quoted field at end of CSV"
            )));
        }
        if record.len() != headers.len() {
            return Err(ScheduleError::Parse(format!(
                "row {row}: expected {} columns, found {}",
                headers.len(),
                record.len()
            )));
        }

        if let Some(tc) = time_col_idx {
            let timestamp_raw = record.get(tc).unwrap_or("").trim();
            let (timestamp, has_offset) =
                parse_timestamp(timestamp_raw, fallback_offset).map_err(|msg| {
                    ScheduleError::Parse(format!(
                        "row {row}: failed to parse timestamp `{timestamp_raw}`: {msg}"
                    ))
                })?;
            if has_offset {
                saw_offset = true;
            } else {
                saw_naive = true;
            }
            timestamps.push(timestamp);
        }

        for (out_col_idx, src_col_idx) in source_col_indices.iter().enumerate() {
            let raw = record.get(*src_col_idx).unwrap_or("").trim();
            // Two-stage parse (the psm3 precedent): an unreadable number and
            // a non-finite number are different defects and the error must
            // name which one occurred. `f64::from_str` accepts "nan"/"inf",
            // so the finite check must be explicit.
            let value = raw.parse::<f64>().map_err(|_| {
                ScheduleError::Parse(format!(
                    "row {row}: failed to parse value `{raw}` in column `{}` as a number",
                    data_column_names[out_col_idx]
                ))
            })?;
            // `f64::from_str` accepts "nan"/"inf"; non-finite schedule data
            // is corrupt and would otherwise be silently absorbed downstream
            // (NaN compares false against every threshold). Reject at the
            // boundary — the earliest stage — naming the row and column.
            if !value.is_finite() {
                return Err(ScheduleError::Parse(format!(
                    "row {row}: non-finite value `{raw}` in column `{}`; \
                     schedule data must be finite",
                    data_column_names[out_col_idx]
                )));
            }
            // The Fahrenheit columns convert once per value, at the parse.
            let value = if fahrenheit_columns[out_col_idx] {
                hares_physics::units::temperature_f_to_c(value)
            } else {
                value
            };
            columns[out_col_idx].push(value);
        }
    }

    let num_data_rows = columns.first().map_or(0, |c| c.len());
    if num_data_rows == 0 {
        return Err(ScheduleError::Parse(
            "schedule CSV contains no data rows".to_string(),
        ));
    }

    let timestamp_origin = if is_index_based {
        ScheduleTimestampOrigin::SyntheticAnnual
    } else if saw_offset && saw_naive {
        return Err(ScheduleError::Parse(
            "schedule CSV mixes timestamps with and without a UTC offset; the two are \
             addressed differently, so every row must carry the same convention"
                .to_string(),
        ));
    } else if saw_offset {
        ScheduleTimestampOrigin::ExplicitOffsetAware
    } else {
        ScheduleTimestampOrigin::ExplicitLocalNaive
    };

    let source_step_secs;
    if is_index_based {
        // Index-based schedule (no timestamp column): generate synthetic
        // timestamps from row count, matching OCHRE's set_annual_index.
        source_step_secs = infer_index_step_secs(num_data_rows)?;
        timestamps = generate_annual_timestamps(num_data_rows, source_step_secs, weather_meta)?;
    } else {
        source_step_secs = infer_step_secs(&timestamps)?;
    }

    let mut column_index = HashMap::with_capacity(data_column_names.len());
    for (idx, name) in data_column_names.iter().enumerate() {
        column_index.insert(name.clone(), idx);
    }

    let num_columns = data_column_names.len();
    timestamps.shrink_to_fit();
    let mut columns: Vec<ScheduleColumn> = columns
        .into_iter()
        .map(ScheduleColumn::from_values)
        .collect();
    for column in &mut columns {
        column.shrink_to_fit();
    }
    let series = ScheduleTimeSeries {
        timestamps: Arc::new(timestamps),
        column_names: data_column_names,
        columns,
        column_index,
        source_step_secs,
        column_aggregations: vec![ColumnAggregation::Mean; num_columns],
        timestamp_origin,
        column_lifecycle: ScheduleColumnLifecycle::default(),
    };

    if let Some((simulation_start, simulation_end)) = coverage_period {
        validate_coverage(&series, simulation_start, simulation_end)?;
    }

    Ok(series)
}

/// The schedule CSV's time-column vocabulary: the accepted names are
/// `timestamp` and `time` (case-insensitive, the header's own trim). A
/// header that names a time column under any other spelling (an `Hour`
/// column, a `date_time` epoch column, a `Time Stamp` spelling) is
/// rejected rather than parsed as data: its numeric values would divide
/// the year, and the file would be accepted with the timestamps inferred
/// from row order and the would-be time column left in the custom
/// domain. The match is on the header's alphanumerics lowercased, so
/// `time_stamp` and `date_time` normalize into the vocabulary without
/// being accepted spellings.
const TIME_LIKE_HEADERS: &[&str] = &[
    "time",
    "timestamp",
    "hour",
    "hourofyear",
    "date",
    "datetime",
    "dateandtime",
    "localtime",
    "epoch",
    "epochtime",
    "unixtime",
];

fn time_like_header(header: &str) -> bool {
    let normalized: String = header
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    TIME_LIKE_HEADERS.contains(&normalized.as_str())
}

fn detect_time_column(headers: &[String]) -> Option<usize> {
    headers.iter().position(|h| {
        let trimmed = h.trim();
        trimmed.eq_ignore_ascii_case("timestamp") || trimmed.eq_ignore_ascii_case("time")
    })
}

/// Infer step size from an index-based (no-timestamp) annual schedule.
///
/// Mirrors OCHRE's `set_annual_index`: the row count must evenly divide
/// 525600 minutes (365 days). Returns the step size in seconds.
fn infer_index_step_secs(num_rows: usize) -> Result<u32, ScheduleError> {
    const MINUTES_PER_YEAR: u64 = 525_600; // 365 * 24 * 60

    if num_rows == 0 {
        return Err(ScheduleError::Parse(
            "index-based schedule has no data rows".to_string(),
        ));
    }

    let n = num_rows as u64;

    // Check if n divides 8760 evenly and 525600 divides by n evenly
    // (matching OCHRE: `n % 8760 == 0 and 525600 % n == 0`)
    if n.is_multiple_of(8760) && MINUTES_PER_YEAR.is_multiple_of(n) {
        let step_minutes = MINUTES_PER_YEAR / n;
        return Ok((step_minutes * 60) as u32);
    }

    // OCHRE also allows n == rows+1 (inclusive end): `n % 8760 == 1`
    let n_minus_1 = n.saturating_sub(1);
    if n_minus_1 > 0 && n_minus_1.is_multiple_of(8760) && MINUTES_PER_YEAR.is_multiple_of(n_minus_1)
    {
        let step_minutes = MINUTES_PER_YEAR / n_minus_1;
        return Ok((step_minutes * 60) as u32);
    }

    Err(ScheduleError::Parse(format!(
        "index-based schedule has {num_rows} rows which is not compatible with annual data \
         (must evenly divide 525600 minutes)"
    )))
}

/// Generate synthetic annual timestamps for an index-based schedule.
fn generate_annual_timestamps(
    num_rows: usize,
    step_secs: u32,
    weather_meta: Option<&WeatherMeta>,
) -> Result<Vec<DateTime<FixedOffset>>, ScheduleError> {
    let offset = weather_meta
        .map(weather_timezone_offset)
        .transpose()?
        .flatten()
        .unwrap_or(FixedOffset::east_opt(0).expect("UTC offset is valid"));

    // Index-based schedules are cyclic annual data -- the exact year does not
    // affect simulation results.  We use 2007 (a non-leap year consistent with
    // the BEopt default CalendarYear) so generated timestamps never land on
    // Feb 29.
    let year: i32 = 2007;
    let start = offset
        .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
        .single()
        .ok_or_else(|| {
            ScheduleError::Validation(format!(
                "cannot construct start timestamp for year {year} with offset {offset}"
            ))
        })?;

    let step = Duration::seconds(i64::from(step_secs));
    let timestamps: Vec<_> = (0..num_rows).map(|i| start + step * i as i32).collect();

    Ok(timestamps)
}

fn weather_timezone_offset(meta: &WeatherMeta) -> Result<Option<FixedOffset>, ScheduleError> {
    let secs = (meta.timezone_offset_h * 3600.0).round() as i32;
    if secs.unsigned_abs() > 86_399 {
        return Err(ScheduleError::Validation(format!(
            "WeatherMeta.timezone_offset_h out of range: {}",
            meta.timezone_offset_h
        )));
    }
    Ok(FixedOffset::east_opt(secs))
}

fn infer_step_secs(timestamps: &[DateTime<FixedOffset>]) -> Result<u32, ScheduleError> {
    if timestamps.len() < 2 {
        return Err(ScheduleError::Validation(
            "schedule must contain at least two rows to infer timestep".to_string(),
        ));
    }

    let first_delta = timestamps[1] - timestamps[0];
    let step_secs = first_delta.num_seconds();
    if step_secs <= 0 {
        return Err(ScheduleError::Validation(format!(
            "non-positive timestep detected: {step_secs}s"
        )));
    }

    for i in 1..(timestamps.len() - 1) {
        let delta = (timestamps[i + 1] - timestamps[i]).num_seconds();
        if delta != step_secs {
            return Err(ScheduleError::Validation(format!(
                "non-uniform timestep at row {}: expected {step_secs}s, found {delta}s",
                i + 2
            )));
        }
    }

    u32::try_from(step_secs).map_err(|_| {
        ScheduleError::Parse(format!("schedule step size {step_secs}s exceeds u32 range"))
    })
}

fn validate_coverage(
    series: &ScheduleTimeSeries,
    simulation_start: DateTime<FixedOffset>,
    simulation_end: DateTime<FixedOffset>,
) -> Result<(), ScheduleError> {
    if simulation_end <= simulation_start {
        return Err(ScheduleError::Coverage(
            "simulation_end must be after simulation_start".to_string(),
        ));
    }

    if let Some(warning) = series.coverage_warning(simulation_start, simulation_end) {
        return Err(ScheduleError::Coverage(warning.message));
    }
    Ok(())
}

/// Parse one schedule timestamp, returning the localized instant and whether
/// the raw text carried an explicit timezone offset.
///
/// An RFC 3339 or numeric-offset form carries its own offset (`true`); a naive
/// form is localized through the `WeatherMeta` fallback (`false`). The flag is
/// what lets the parser reject a file that mixes the two conventions.
fn parse_timestamp(
    raw: &str,
    fallback_offset: Option<FixedOffset>,
) -> Result<(DateTime<FixedOffset>, bool), String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok((dt, true));
    }

    for fmt in [
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%d %H:%M:%S %:z",
        "%Y-%m-%d %H:%M %:z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%d %H:%M%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(raw, fmt) {
            return Ok((dt, true));
        }
    }

    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            let offset = fallback_offset.ok_or_else(|| {
                "timestamp has no timezone and no WeatherMeta fallback was provided".to_string()
            })?;
            let local = offset
                .from_local_datetime(&naive)
                .single()
                .ok_or_else(|| "failed to localize timestamp with fallback timezone".to_string())?;
            return Ok((local, false));
        }
    }

    Err("unrecognized timestamp format".to_string())
}

pub(crate) fn normalize_column_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip a leading UTF-8 BOM and open a record-span reader over the
/// stripped contents: a `has_headers(false)` / `flexible(true)` reader whose
/// byte offsets index the returned string, which the caller keeps alongside
/// the reader for span and line diagnostics. (`csv-core` strips a BOM from
/// the fields it yields but leaves its bytes in the raw record span, and
/// `str::trim` does not remove U+FEFF, so an unstripped BOM makes a leading
/// blank line read as a non-blank record.)
pub(crate) fn csv_record_reader(contents: &str) -> (&str, csv::Reader<&[u8]>) {
    let contents = contents.strip_prefix('\u{FEFF}').unwrap_or(contents);
    let reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(contents.as_bytes());
    (contents, reader)
}

/// A CSV source's physical line breaks, so a record's byte offset can be
/// mapped to the 1-based physical line it starts on.
///
/// The `csv` crate's recorded position cannot be used directly: on a CRLF
/// row the `\r` ends the record and the terminator's remainder (and any
/// empty lines after it) is consumed by the next record's read, so its line
/// and byte lag behind. Build one index over the same bytes the reader
/// reads and ask it for each record's line; the shipped construction tables
/// are CRLF.
pub(crate) struct PhysicalLineIndex<'a> {
    source: &'a [u8],
    line_break_offsets: Vec<usize>,
}

impl<'a> PhysicalLineIndex<'a> {
    /// Precompute the physical line-break offsets of `source`: LF, CRLF
    /// (counted once at its LF), or a standalone CR, which the CSV reader
    /// also accepts as a terminator.
    pub(crate) fn new(source: &'a [u8]) -> Self {
        let line_break_offsets = source
            .iter()
            .enumerate()
            .filter_map(|(offset, byte)| {
                (*byte == b'\n' || (*byte == b'\r' && source.get(offset + 1) != Some(&b'\n')))
                    .then_some(offset)
            })
            .collect();
        Self {
            source,
            line_break_offsets,
        }
    }

    /// The 1-based physical line containing the record whose `csv-core`
    /// position reports `byte_offset`: advance past the run of terminator
    /// bytes the previous read left at the span's start, then count the
    /// line breaks strictly before it.
    pub(crate) fn line_at(&self, byte_offset: u64) -> u64 {
        let start = skip_record_terminators(self.source, byte_offset as usize);
        1 + self
            .line_break_offsets
            .partition_point(|&offset| offset < start) as u64
    }

    /// The 1-based physical line containing the record whose `csv-core`
    /// position reports `byte_offset`, when the reader also skips
    /// `comment`-prefixed lines.
    ///
    /// `csv-core` snapshots the reader position before it discards the
    /// terminator run and any comment lines that precede the record, so the
    /// offset can sit on a terminator byte or at the start of a comment.
    /// Advance past alternating terminator runs and comment lines, then
    /// count the line breaks strictly before the record. The reader strips
    /// an initial UTF-8 BOM without reflecting it in the record's contents,
    /// so skip it here before looking for a leading comment.
    pub(crate) fn line_at_with_comment(&self, byte_offset: u64, comment: u8) -> u64 {
        let mut start = byte_offset as usize;
        if start == 0 && self.source.starts_with(b"\xef\xbb\xbf") {
            start = 3;
        }
        loop {
            let after_terminators = skip_record_terminators(self.source, start);
            if after_terminators != start {
                start = after_terminators;
                continue;
            }
            if self.source.get(start) != Some(&comment) {
                break;
            }
            start = comment_end(self.source, start);
        }
        1 + self
            .line_break_offsets
            .partition_point(|&offset| offset < start) as u64
    }
}

/// Advance a byte offset to the line feed that ends the comment it sits on,
/// or to end of input when the comment is the last line.
///
/// `csv-core`'s comment state is left only by a line feed, so a comment
/// terminated by a standalone carriage return keeps consuming the following
/// physical lines as comment content; matching that keeps the resolved line
/// identical to the reader's own record position.
fn comment_end(source: &[u8], mut offset: usize) -> usize {
    while let Some(&byte) = source.get(offset) {
        if byte == b'\n' {
            break;
        }
        offset += 1;
    }
    offset
}

/// Advance a byte offset past a run of CSV record-terminator bytes (`\n` or
/// `\r`). `csv-core` leaves the previous terminator's remainder (and any
/// blank lines after it) at the start of the next record's reported span on
/// CRLF input, so both the record's raw span and its physical line begin
/// after that run.
fn skip_record_terminators(source: &[u8], mut offset: usize) -> usize {
    while matches!(source.get(offset), Some(b'\n' | b'\r')) {
        offset += 1;
    }
    offset
}

/// Read the next non-blank CSV record, returning the byte span of its raw
/// input, or `None` at end of input. Reader errors surface as `csv::Error`
/// so callers map them into their own error type.
///
/// `csv-core` skips truly empty lines but emits a whitespace-only line as a
/// one-field record; the raw span distinguishes such a line (skipped) from a
/// quoted empty field (kept).
pub(crate) fn next_record_span(
    reader: &mut csv::Reader<&[u8]>,
    record: &mut csv::StringRecord,
    contents: &str,
) -> Result<Option<(usize, usize)>, csv::Error> {
    loop {
        if !reader.read_record(record)? {
            return Ok(None);
        }
        let start = skip_record_terminators(
            contents.as_bytes(),
            record
                .position()
                .map_or(0, |position| position.byte() as usize),
        );
        let end = reader.position().byte() as usize;
        if contents
            .get(start..end)
            .is_some_and(|raw| !raw.trim().is_empty())
        {
            return Ok(Some((start, end)));
        }
    }
}

/// Map a `csv::Error` to a row-numbered schedule parse error.
fn csv_parse_error(err: csv::Error, lines: &PhysicalLineIndex) -> ScheduleError {
    let row = err
        .position()
        .map_or("unknown row".to_string(), |position| {
            format!("row {}", lines.line_at(position.byte()))
        });
    ScheduleError::Parse(format!("{row}: malformed CSV: {err}"))
}

/// Whether the record spanning `contents[start..end]` is the input's last
/// bytes and ends inside an unterminated quoted field.
///
/// `csv-core` closes a still-open quoted field at end of input without
/// reporting it, so a truncated final quoted value would otherwise parse as
/// if its closing quote were present. Once the reader enters a quoted field,
/// record terminators are consumed as field content, so an unclosed quoted
/// field swallows every remaining byte through EOF: only a record whose span
/// reaches the end of the input can end inside one, and any earlier record
/// was closed by an unquoted terminator. Checking the span end first keeps
/// the scan O(1) per record instead of re-reading the rest of the file.
pub(crate) fn ends_inside_unterminated_quote(contents: &str, start: usize, end: usize) -> bool {
    end == contents.len()
        && contents
            .get(start..end)
            .is_some_and(ends_inside_quoted_field)
}

/// Whether a raw CSV record ends inside an unterminated quoted field.
///
/// `csv-core` closes a still-open quoted field when the input ends instead of
/// reporting it, so this mirrors its field-start rule: a quote opens a quoted
/// field only as a field's first byte, a line terminator before any field
/// content is discarded, and a quote inside an unquoted field stays literal.
fn ends_inside_quoted_field(raw: &str) -> bool {
    #[derive(Clone, Copy)]
    enum State {
        FieldStart,
        Unquoted,
        Quoted,
        AfterQuote,
    }

    let mut state = State::FieldStart;
    for byte in raw.bytes() {
        state = match (state, byte) {
            (State::FieldStart, b'"') => State::Quoted,
            (State::FieldStart, b',' | b'\n' | b'\r') => State::FieldStart,
            (State::FieldStart, _) => State::Unquoted,
            (State::Unquoted, b',') => State::FieldStart,
            (State::Unquoted, _) => State::Unquoted,
            (State::Quoted, b'"') => State::AfterQuote,
            (State::Quoted, _) => State::Quoted,
            (State::AfterQuote, b'"') => State::Quoted,
            (State::AfterQuote, b',') => State::FieldStart,
            (State::AfterQuote, _) => State::Unquoted,
        };
    }
    matches!(state, State::Quoted)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::{DateTime, Duration, FixedOffset};

    use super::{
        ColumnAggregation, PhysicalLineIndex, ScheduleColumn, ScheduleError, ScheduleTimeSeries,
        ScheduleTimestampOrigin, parse_schedule_csv, parse_schedule_csv_str,
    };
    use crate::weather::{WeatherDstDates, WeatherMeta};

    /// Writes the CSV into a directory removed when the returned `TempDir`
    /// drops (panics included).
    fn write_temp_csv(csv_contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("schedule.csv");
        fs::write(&path, csv_contents).expect("failed to write temporary schedule CSV");
        (dir, path)
    }

    fn schedule_csv_15min_with_tz() -> String {
        [
            "Time,Clothes Washer  (kW),HVAC Heating (C)",
            "2021-01-01T00:00:00-07:00,0.1,20.0",
            "2021-01-01T00:15:00-07:00,0.2,20.5",
            "2021-01-01T00:30:00-07:00,0.3,21.0",
            "2021-01-01T00:45:00-07:00,0.4,21.5",
        ]
        .join("\n")
    }

    fn weather_meta() -> WeatherMeta {
        WeatherMeta {
            location: "Test".to_string(),
            latitude: 39.7,
            longitude: -105.0,
            timezone_offset_h: -7.0,
            elevation_m: 1600.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: crate::weather::RecordLabel::IntervalEnd,
            stamp_convention: crate::weather::StampConvention::Standard,
            data_period: crate::weather::DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: crate::weather::PressureSource::Explicit,
            timezone_source: crate::WeatherTimezoneSource::Explicit,
        }
    }

    fn parse_fixed(ts: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(ts).expect("valid RFC3339 timestamp")
    }

    // A header that names a time column under any other spelling is
    // rejected, naming the header and the accepted names: an `Hour`
    // column parsed as data (its numeric values dividing the year) would
    // have the file accepted with timestamps inferred from row order and
    // the would-be time column left in the custom domain.
    #[test]
    fn an_unrecognized_time_like_header_is_rejected() {
        let rows: Vec<String> = (1..=8760).map(|h| format!("{h},0.5")).collect();
        let csv = ["Hour,Load (kW)".to_string()]
            .into_iter()
            .chain(rows)
            .collect::<Vec<_>>()
            .join("\n");
        let err = parse_schedule_csv_str(&csv, &["Load (kW)"], None, None)
            .expect_err("an `Hour` header is not data and not an accepted time column");
        let shown = err.to_string();
        assert!(
            shown.contains("Hour"),
            "the error names the header: {shown}"
        );
        assert!(
            shown.contains("timestamp") && shown.contains("time"),
            "the error names the accepted time-column names: {shown}"
        );
    }

    #[test]
    fn parses_rows_and_normalizes_column_names() {
        let csv = schedule_csv_15min_with_tz();
        let series = parse_schedule_csv_str(
            &csv,
            &["Clothes Washer (kW)", "HVAC Heating (C)"],
            None,
            None,
        )
        .expect("schedule should parse");

        assert_eq!(series.len(), 4);
        assert_eq!(series.column_names[0], "Clothes Washer (kW)");
        assert_eq!(series.column_names[1], "HVAC Heating (C)");
        assert_eq!(series.source_step_secs, 900);
    }

    #[test]
    fn resample_from_15min_to_60s_holds_source_rows() {
        let csv = schedule_csv_15min_with_tz();
        let series = parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");
        let upsampled = series.resample(60).expect("upsample should work");

        // The held source-resolution rows: no expanded copy, the rows' own
        // step unchanged. The per-step read divides by the expansion the
        // environment derives (the rows' step over the sim step), the
        // zero-order hold the readers see.
        assert_eq!(upsampled.source_step_secs, 900);
        assert_eq!(upsampled.len(), 4);
        let factor = upsampled.source_step_secs / 60;
        assert_eq!(factor, 15);
        assert!(
            upsampled.columns[0]
                .iter()
                .take(1)
                .all(|v| (v - 0.1).abs() < 1e-9)
        );
        assert!(
            upsampled.columns[0]
                .iter()
                .skip(1)
                .take(1)
                .all(|v| (v - 0.2).abs() < 1e-9)
        );
        // Every per-step read is the held row's value, bitwise.
        for step in 0..upsampled.len() * factor as usize {
            let read = upsampled.columns[0].get(step / factor as usize);
            let expected = series.columns[0].get(step / factor as usize);
            assert_eq!(read.to_bits(), expected.to_bits());
        }
    }

    /// Build a 1-minute schedule with 10 rows.
    /// Column 0 (index 0): temperature-like values  [10.0, 20.0, 30.0, 40.0, 50.0, ...]
    /// Column 1 (index 1): energy-like values        [1.0, 2.0, 3.0, 4.0, 5.0, ...]
    fn schedule_csv_1min_10rows() -> String {
        let mut lines = vec!["Time,Temp (C),Energy (kWh)".to_string()];
        for i in 0..10_u32 {
            let mins = i;
            lines.push(format!(
                "2021-01-01T00:{:02}:00-07:00,{:.1},{:.1}",
                mins,
                (i + 1) as f64 * 10.0,
                (i + 1) as f64,
            ));
        }
        lines.join("\n")
    }

    #[test]
    fn resample_downsamples_1min_to_5min_mean() {
        let csv = schedule_csv_1min_10rows();
        let series = parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");
        assert_eq!(series.source_step_secs, 60);

        let downsampled = series
            .resample(300)
            .expect("5-minute downsample should work");

        assert_eq!(downsampled.source_step_secs, 300);
        assert_eq!(downsampled.len(), 2);

        // Group 0: rows with values 10, 20, 30, 40, 50 → mean = 30
        // Group 1: rows with values 60, 70, 80, 90, 100 → mean = 80
        let temp_col = &downsampled.columns[0];
        assert!(
            (temp_col.get(0) - 30.0).abs() < 1e-9,
            "expected mean 30.0, got {}",
            temp_col.get(0)
        );
        assert!(
            (temp_col.get(1) - 80.0).abs() < 1e-9,
            "expected mean 80.0, got {}",
            temp_col.get(1)
        );
    }

    #[test]
    fn resample_downsamples_1min_to_5min_sum() {
        let csv = schedule_csv_1min_10rows();
        let mut series =
            parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");
        // Mark column 1 (Energy) as Sum.
        series.column_aggregations[1] = ColumnAggregation::Sum;

        let downsampled = series
            .resample(300)
            .expect("5-minute downsample should work");

        // Group 0: 1 + 2 + 3 + 4 + 5 = 15
        // Group 1: 6 + 7 + 8 + 9 + 10 = 40
        let energy_col = &downsampled.columns[1];
        assert!(
            (energy_col.get(0) - 15.0).abs() < 1e-9,
            "expected sum 15.0, got {}",
            energy_col.get(0)
        );
        assert!(
            (energy_col.get(1) - 40.0).abs() < 1e-9,
            "expected sum 40.0, got {}",
            energy_col.get(1)
        );
    }

    #[test]
    fn resample_downsamples_preserves_total_energy() {
        let csv = schedule_csv_1min_10rows();
        let mut series =
            parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");
        series.column_aggregations[1] = ColumnAggregation::Sum;

        let original_sum: f64 = series.columns[1].iter().sum();
        let downsampled = series
            .resample(300)
            .expect("5-minute downsample should work");
        let downsampled_sum: f64 = downsampled.columns[1].iter().sum();

        assert!(
            (original_sum - downsampled_sum).abs() < 1e-9,
            "total energy should be preserved: original={original_sum}, downsampled={downsampled_sum}"
        );
    }

    #[test]
    fn resample_downsamples_preserves_mean() {
        let csv = schedule_csv_1min_10rows();
        let series = parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");

        let original_mean: f64 =
            series.columns[0].iter().sum::<f64>() / series.columns[0].len() as f64;
        let downsampled = series
            .resample(300)
            .expect("5-minute downsample should work");
        let downsampled_mean: f64 =
            downsampled.columns[0].iter().sum::<f64>() / downsampled.columns[0].len() as f64;

        assert!(
            (original_mean - downsampled_mean).abs() < 1e-9,
            "mean of Mean column should be preserved: original={original_mean}, downsampled={downsampled_mean}"
        );
    }

    #[test]
    fn resample_rejects_non_multiple_downsample() {
        let csv = schedule_csv_15min_with_tz();
        let series = parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");
        // 900s source, 1800s target is a valid multiple, but 1000s is not.
        let err = series
            .resample(1000)
            .expect_err("non-multiple downsample should be rejected");

        assert!(matches!(err, ScheduleError::Resample(_)));
    }

    #[test]
    fn resample_rejects_an_incomplete_final_downsample_group() {
        let mut csv = schedule_csv_1min_10rows();
        csv.push_str("\n2021-01-01T00:10:00-07:00,110.0,11.0");
        let series = parse_schedule_csv_str(&csv, &[], None, None).expect("the schedule parses");

        let err = series
            .resample(300)
            .expect_err("an incomplete final group must not silently drop its source row");
        assert!(matches!(err, ScheduleError::Resample(_)));
        assert!(
            err.to_string().contains("11") && err.to_string().contains("300"),
            "the error names the source length and target step: {err}"
        );
    }

    #[test]
    fn inclusive_end_index_schedule_downsamples_without_rejecting_its_endpoint() {
        let mut csv = String::from("load\n");
        for row in 0..=8760 {
            csv.push_str(&format!("{row}.0\n"));
        }
        let series =
            parse_schedule_csv_str(&csv, &[], None, None).expect("the inclusive-end CSV parses");
        assert_eq!(series.source_step_secs, 3600);
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::SyntheticAnnual
        );

        let downsampled = series
            .resample(7200)
            .expect("the duplicate annual endpoint is not a partial data group");
        assert_eq!(downsampled.len(), 4380);
        assert_eq!(downsampled.source_step_secs, 7200);
        assert_eq!(downsampled.columns[0].get(0), 0.5);
        assert_eq!(downsampled.columns[0].get(4379), 8758.5);
    }

    #[test]
    fn missing_required_column_returns_typed_error() {
        let csv = schedule_csv_15min_with_tz();
        let err = parse_schedule_csv_str(&csv, &["Not Present (kW)"], None, None)
            .expect_err("missing required column should fail");

        match err {
            ScheduleError::MissingRequiredColumns { missing } => {
                assert_eq!(missing, vec!["Not Present (kW)"])
            }
            other => panic!("expected MissingRequiredColumns, got {other}"),
        }
    }

    #[test]
    fn coverage_gap_is_reported() {
        let csv = schedule_csv_15min_with_tz();
        let start = parse_fixed("2020-12-31T23:45:00-07:00");
        let end = parse_fixed("2021-01-01T01:15:00-07:00");

        let err = parse_schedule_csv_str(&csv, &[], None, Some((start, end)))
            .expect_err("coverage gap should fail");
        assert!(matches!(err, ScheduleError::Coverage(_)));
        assert!(err.to_string().contains("missing start coverage"));
        assert!(err.to_string().contains("missing end coverage"));
    }

    #[test]
    fn coverage_validation_accepts_synthetic_annual_for_any_run_year() {
        let mut csv = String::from("load\n");
        for _ in 0..8760 {
            csv.push_str("1.0\n");
        }
        let start = parse_fixed("2023-07-01T00:00:00-07:00");
        let end = start + Duration::hours(2);

        parse_schedule_csv_str(&csv, &[], None, Some((start, end)))
            .expect("an annual cycle covers a run in any year");
    }

    #[test]
    fn coverage_validation_compares_naive_schedules_by_wall_clock() {
        let csv = [
            "timestamp,load",
            "2021-01-01 00:00:00,1.0",
            "2021-01-01 01:00:00,2.0",
        ]
        .join("\n");
        let mut meta = weather_meta();
        meta.timezone_offset_h = 0.0;
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let end = parse_fixed("2021-01-01T02:00:00-07:00");

        parse_schedule_csv_str(&csv, &[], Some(&meta), Some((start, end)))
            .expect("naive coverage uses wall-clock fields, not the placeholder's UTC instants");
    }

    #[test]
    fn timezone_fallback_from_weather_meta() {
        let csv = [
            "timestamp,Load (kW)",
            "2021-01-01 00:00:00,1.0",
            "2021-01-01 00:15:00,2.0",
        ]
        .join("\n");

        let series = parse_schedule_csv_str(&csv, &[], Some(&weather_meta()), None)
            .expect("weather timezone fallback should parse");
        let first = series.timestamps[0];
        assert_eq!(first.offset().local_minus_utc(), -7 * 3600);
    }

    #[test]
    fn timezone_required_when_timestamp_has_no_offset() {
        let csv = [
            "timestamp,Load (kW)",
            "2021-01-01 00:00:00,1.0",
            "2021-01-01 00:15:00,2.0",
        ]
        .join("\n");

        let err = parse_schedule_csv_str(&csv, &[], None, None)
            .expect_err("missing timezone info should fail");
        assert!(
            err.to_string()
                .contains("no WeatherMeta fallback was provided")
        );
    }

    #[test]
    fn get_value_reports_missing_column_and_bad_index() {
        let csv = schedule_csv_15min_with_tz();
        let series: ScheduleTimeSeries =
            parse_schedule_csv_str(&csv, &[], None, None).expect("schedule should parse");

        let missing = series
            .get_value("Not There (kW)", 0)
            .expect_err("missing column should error");
        assert!(matches!(missing, ScheduleError::ColumnNotFound { .. }));

        let oob = series
            .get_value("Clothes Washer (kW)", 10)
            .expect_err("oob index should error");
        assert!(matches!(oob, ScheduleError::IndexOutOfRange { .. }));
    }

    #[test]
    fn parse_schedule_csv_reads_from_path() {
        let csv = schedule_csv_15min_with_tz();
        let (_dir, path) = write_temp_csv(&csv);

        let result = parse_schedule_csv(&path, &[], None, None);

        assert!(result.is_ok());
    }

    #[test]
    fn non_finite_schedule_values_are_rejected_at_the_parse_boundary() {
        // `parse::<f64>()` accepts "nan"/"inf"; admitted at the boundary
        // they would be silently absorbed downstream (NaN compares false
        // against every threshold, degrading to "no load"). The loader
        // must reject them, naming the row and column.
        for corrupt in ["nan", "inf", "-inf", "NaN", "infinity"] {
            let csv = [
                "Time,Clothes Washer (kW)".to_string(),
                "2021-01-01T00:00:00-07:00,0.1".to_string(),
                format!("2021-01-01T00:15:00-07:00,{corrupt}"),
                "2021-01-01T00:30:00-07:00,0.3".to_string(),
            ]
            .join("\n");

            let err = parse_schedule_csv_str(&csv, &[], None, None)
                .expect_err("non-finite schedule value must be rejected at parse");
            assert!(
                err.to_string().contains("non-finite"),
                "error must name the defect for input {corrupt:?}, got: {err}"
            );
            assert!(
                err.to_string().contains("Clothes Washer"),
                "error must name the column for input {corrupt:?}, got: {err}"
            );
        }
    }

    /// A one-column series over `timestamps` with the given provenance, for
    /// exercising parsing-adjacent behavior without a CSV.
    fn explicit_series(
        timestamps: Vec<DateTime<FixedOffset>>,
        source_step_secs: u32,
        timestamp_origin: ScheduleTimestampOrigin,
    ) -> ScheduleTimeSeries {
        let n = timestamps.len();
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["load".to_string()],
            columns: vec![ScheduleColumn::from_values(vec![0.0; n])],
            column_index: [("load".to_string(), 0usize)].into_iter().collect(),
            source_step_secs,
            column_aggregations: vec![ColumnAggregation::Mean],
            timestamp_origin,
            column_lifecycle: Default::default(),
        }
    }

    /// A clone shares every column and the timestamps by pointer; writing
    /// one column detaches only that column, leaving the sibling's value
    /// and every other column shared.
    #[test]
    fn a_write_detaches_only_the_touched_column() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        series
            .add_column("second", vec![1.0, 2.0, 3.0, 4.0], ColumnAggregation::Mean)
            .expect("the second column appends");

        let sibling = series.clone();
        assert!(
            Arc::ptr_eq(&series.timestamps, &sibling.timestamps),
            "the clone shares the timestamps"
        );
        for (col, (a, b)) in series.columns.iter().zip(&sibling.columns).enumerate() {
            assert!(a.shares_storage_with(b), "the clone shares column {col}");
        }

        series.column_mut(0).expect("column 0")[0] = 9.0;
        assert!(
            !series.columns[0].shares_storage_with(&sibling.columns[0]),
            "the written column detached from the clone"
        );
        assert_eq!(
            sibling.columns[0].get(0).to_bits(),
            0.0_f64.to_bits(),
            "the sibling keeps the original value"
        );
        assert!(
            series.columns[1].shares_storage_with(&sibling.columns[1]),
            "the untouched column stays shared"
        );
    }

    /// `add_column_shared` reuses the source allocation, so the appended
    /// column and its source are one allocation until one is detached.
    #[test]
    fn add_column_shared_reuses_the_source_allocation() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        let shared = ScheduleColumn::from_values(vec![1.0, 2.0, 3.0, 4.0]);
        series
            .add_column_shared("copy", shared.clone(), ColumnAggregation::Mean)
            .expect("the shared column appends");
        let idx = series.column_index["copy"];
        assert!(
            series.columns[idx].shares_storage_with(&shared),
            "the appended column is the source allocation"
        );
    }

    /// A derived append on one clone leaves a sibling clone untouched: the
    /// derived column exists only on the appended clone, and the shared
    /// originals stay one allocation.
    #[test]
    fn appending_a_derived_column_leaves_a_sibling_clone_untouched() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut first = explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        let second = first.clone();
        let idx = first
            .append_derived_column("derived", vec![1.0; 4], ColumnAggregation::Mean)
            .expect("the derived column appends");
        assert_eq!(idx, 1);
        assert_eq!(first.columns.len(), 2);
        assert_eq!(second.columns.len(), 1, "the sibling clone did not grow");
        assert!(
            first.columns[0].shares_storage_with(&second.columns[0]),
            "the original column stays shared"
        );
        assert!(!second.column_index.contains_key("derived"));
    }

    #[test]
    fn identical_derived_values_reuse_the_existing_column() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        let first = series
            .append_derived_column("derived", vec![1.0, 2.0, 3.0, 4.0], ColumnAggregation::Mean)
            .expect("the first derived column appends");
        let existing = series.columns[first].clone();

        let second = series
            .append_derived_column("derived", vec![1.0, 2.0, 3.0, 4.0], ColumnAggregation::Mean)
            .expect("identical content resolves to the existing column");

        assert_eq!(second, first);
        assert_eq!(series.columns.len(), 2, "no duplicate column is appended");
        assert!(
            series.columns[first].shares_storage_with(&existing),
            "the existing allocation is reused"
        );

        let equivalent_lazy =
            ScheduleColumn::scaled(&ScheduleColumn::from_values(vec![0.5, 1.0, 1.5, 2.0]), 2.0);
        let lazy = series
            .append_derived_column_lazy("derived", equivalent_lazy, ColumnAggregation::Mean)
            .expect("equal lazy and materialized values resolve to the existing column");
        assert_eq!(lazy, first);
        assert_eq!(
            series.columns.len(),
            2,
            "cross-representation equality does not append a duplicate"
        );
    }

    #[test]
    fn retiring_derived_columns_reuses_free_slots_without_renumbering_live_columns() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        series
            .add_column("base", vec![1.0; 4], ColumnAggregation::Mean)
            .expect("base column appends");
        let draw = series
            .append_derived_column("draw", vec![2.0; 4], ColumnAggregation::Mean)
            .expect("draw column appends");
        let power = series
            .append_derived_column("power", vec![3.0; 4], ColumnAggregation::Mean)
            .expect("power column appends");
        assert!(series.is_managed_derived_column(draw));
        assert!(series.is_managed_derived_column(power));

        assert!(series.retire_derived_column(draw));
        assert!(
            !series.column_index.contains_key("draw"),
            "retired column leaves the name index"
        );
        assert!(series.column_names[draw].is_empty());
        assert_eq!(
            series.columns[draw].materialize(),
            vec![0.0; 4],
            "retired column drops its values and source allocation"
        );
        assert_eq!(
            series.column_index["power"], power,
            "retiring an interior slot never renumbers a live column"
        );
        assert_eq!(series.columns[power].get(0), 3.0);

        let replacement = series
            .append_derived_column("replacement", vec![4.0; 4], ColumnAggregation::Mean)
            .expect("replacement reuses the free slot");
        assert_eq!(replacement, draw);
        assert_eq!(series.columns.len(), 4);
        assert_eq!(series.column_index["replacement"], draw);
        assert_eq!(series.column_index["power"], power);
        assert_eq!(series.column_names[draw], "replacement");

        assert!(series.retire_derived_column(power));
        assert_eq!(
            series.columns.len(),
            3,
            "a retired trailing slot is trimmed immediately"
        );
        let next = series
            .append_derived_column("next", vec![5.0; 4], ColumnAggregation::Mean)
            .expect("next derived column appends");
        assert_eq!(next, 3);
        assert_eq!(series.column_index["replacement"], draw);
    }

    #[test]
    fn detached_columns_reserve_original_slots_and_relocate_when_occupied() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        series
            .add_column("base", vec![1.0; 4], ColumnAggregation::Mean)
            .expect("base column appends");
        let detached_idx = series
            .append_derived_column("detached", vec![2.0; 4], ColumnAggregation::Mean)
            .expect("detached column appends");
        let live_idx = series
            .append_derived_column("live", vec![3.0; 4], ColumnAggregation::Mean)
            .expect("live column appends");

        let lease = super::ScheduleColumnLease::new();
        let _guard = lease.guard();
        let next_after_live = series.columns.len();
        let detached = series
            .detach_derived_column(detached_idx, &lease)
            .expect("managed derived column detaches with a reservation");
        let replacement = series
            .append_derived_column("replacement", vec![4.0; 4], ColumnAggregation::Mean)
            .expect("a new column cannot steal the reserved slot");
        assert_eq!(
            replacement, next_after_live,
            "the reserved interior slot blocks reuse while its box is retained"
        );
        assert_eq!(series.column_index["live"], live_idx);

        let restored = series
            .restore_detached_column(detached)
            .expect("the retained column returns to its reserved slot");
        assert_eq!(restored, detached_idx);
        assert_eq!(series.columns[restored].get(0), 2.0);
        assert_eq!(
            series.column_index["replacement"], replacement,
            "restoring the detached column leaves the live column index untouched"
        );

        let lease = super::ScheduleColumnLease::new();
        let guard = lease.guard();
        let detached = series
            .detach_derived_column(live_idx, &lease)
            .expect("the live column detaches with a reservation");
        drop(guard);
        let replacement = series
            .append_derived_column("live", vec![5.0; 4], ColumnAggregation::Mean)
            .expect("a released reservation becomes reclaimable");
        assert_eq!(replacement, live_idx);
        let relocated = series
            .restore_detached_column(detached)
            .expect("the returning column relocates when its old slot is occupied");
        assert_eq!(relocated, series.columns.len() - 1);
        assert_eq!(series.columns[relocated].get(0), 3.0);
        assert_ne!(relocated, replacement);
        assert_eq!(series.column_index["live"], replacement);
        assert_ne!(series.column_names[relocated], "live");
        assert!(
            series
                .column_names
                .iter()
                .any(|name| name.starts_with("live__derived_")),
            "a relocated column whose name is still live receives the derived suffix"
        );
    }

    #[test]
    fn copied_shared_columns_do_not_steal_another_detached_columns_reservation() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        series
            .add_column("base", vec![1.0; 4], ColumnAggregation::Mean)
            .expect("base column appends");
        let shared = series
            .append_derived_column("shared", vec![2.0; 4], ColumnAggregation::Mean)
            .expect("shared column appends");
        let shared_copy = series
            .copy_derived_column(shared)
            .expect("a surviving referrer leaves the original active for copying");
        assert_eq!(series.columns[shared].get(0), 2.0);

        let lease = super::ScheduleColumnLease::new();
        let _guard = lease.guard();
        let original = series
            .detach_derived_column(shared, &lease)
            .expect("the last live referrer detaches with a reservation");
        let relocated = series
            .restore_detached_column(shared_copy)
            .expect("the shared copy restores beside the reserved original");
        assert_ne!(relocated, shared);
        assert_eq!(series.columns[relocated].get(0), 2.0);
        assert!(
            series.column_lifecycle.has_unreleased_reservation(shared),
            "restoring a shared copy preserves the other box's reservation"
        );

        let restored = series
            .restore_detached_column(original)
            .expect("the reservation owner returns to its original slot");
        assert_eq!(restored, shared);
        assert_eq!(series.columns[restored].get(0), 2.0);
        assert_eq!(series.columns[relocated].get(0), 2.0);
    }

    #[test]
    fn base_columns_cannot_be_retired_and_a_derived_column_drops_its_source_graph() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        let source = ScheduleColumn::from_values(vec![1.0, 2.0, 3.0, 4.0]);
        let derived = series
            .append_derived_column_lazy(
                "scaled",
                ScheduleColumn::scaled(&source, 2.0),
                ColumnAggregation::Mean,
            )
            .expect("derived column appends");
        let live = series
            .append_derived_column("live", vec![5.0; 4], ColumnAggregation::Mean)
            .expect("second derived column appends");
        assert!(!series.retire_derived_column(0));
        assert_eq!(
            series.column_index["load"], 0,
            "a base column cannot be retired"
        );
        assert!(!series.is_managed_derived_column(0));
        assert!(series.columns[derived].shares_storage_with(&source));
        assert!(series.retire_derived_column(derived));
        assert!(series.columns[derived].capacity().is_none());
        assert!(
            !series.columns[derived].shares_storage_with(&source),
            "retiring the derived column releases its shared source allocation"
        );
        assert_eq!(series.column_index["live"], live);
    }

    /// Every variant reads the values its materialized computation produces,
    /// bit for bit, including signed zeros, and `iter` yields the same
    /// sequence in order and in reverse.
    #[test]
    fn column_variants_read_their_values_bitwise() {
        let source_values = [0.0, -0.0, 1.5, -2.25, 3.0, -0.0, 4.0];
        let source = ScheduleColumn::from_shared(Arc::new(source_values.to_vec()));
        let other_values = [-0.0, 2.0, -0.5, 0.0, -0.0, 7.0, -3.0];
        let other = ScheduleColumn::from_values(other_values.to_vec());

        let scaled_scale = 1.25;
        let div_scale = 0.75;
        let divisor = 60.0;
        let sum_left_scale = 2.5;
        let sum_right_scale = -1.5;

        let cases: [(&str, ScheduleColumn, Vec<f64>); 5] = [
            ("Materialized", source.clone(), source_values.to_vec()),
            (
                "Constant",
                ScheduleColumn::constant(-0.0, source_values.len()),
                vec![-0.0; source_values.len()],
            ),
            (
                "Scaled",
                ScheduleColumn::scaled(&source, scaled_scale),
                source_values.iter().map(|v| v * scaled_scale).collect(),
            ),
            (
                "ScaledDiv",
                ScheduleColumn::scaled_div(&source, div_scale, divisor),
                source_values
                    .iter()
                    .map(|v| (v * div_scale) / divisor)
                    .collect(),
            ),
            (
                "ScaledSumDiv",
                ScheduleColumn::scaled_sum_div(
                    &source,
                    sum_left_scale,
                    &other,
                    sum_right_scale,
                    divisor,
                ),
                source_values
                    .iter()
                    .zip(other_values.iter())
                    .map(|(l, r)| (l * sum_left_scale) / divisor + (r * sum_right_scale) / divisor)
                    .collect(),
            ),
        ];

        for (label, column, expected) in cases {
            assert_eq!(column.len(), expected.len(), "{label}: length");
            for (row, want) in expected.iter().enumerate() {
                assert_eq!(
                    column.get(row).to_bits(),
                    want.to_bits(),
                    "{label}: row {row} ({} vs {want})",
                    column.get(row)
                );
            }
            let want: Vec<u64> = expected.iter().map(|v| v.to_bits()).collect();
            let forward: Vec<u64> = column.iter().map(f64::to_bits).collect();
            assert_eq!(forward, want, "{label}: iter order");
            let mut reverse: Vec<u64> = column.iter().rev().map(f64::to_bits).collect();
            reverse.reverse();
            assert_eq!(reverse, want, "{label}: reverse iter order");
            assert_eq!(column.materialize(), expected, "{label}: materialize");
            assert_eq!(
                column.iter().len(),
                expected.len(),
                "{label}: ExactSizeIterator length"
            );
        }
    }

    /// A derived column built over an already-derived column flattens to one
    /// level: it reads the same values, and it shares a materialized source's
    /// allocation rather than nesting a derivation.
    #[test]
    fn derived_columns_flatten_to_one_level_and_share_their_source() {
        let source = ScheduleColumn::from_values(vec![1.0, -0.0, 3.0]);
        let first = ScheduleColumn::scaled(&source, 2.0);
        let second = ScheduleColumn::scaled(&first, 3.0);

        for row in 0..source.len() {
            assert_eq!(
                second.get(row).to_bits(),
                (first.get(row) * 3.0).to_bits(),
                "row {row}: the flattened derivation keeps the value"
            );
        }
        // The first derivation shares the materialized source; the second
        // materialized the first into its own backing vector, so it aliases
        // neither the source nor the first derivation.
        assert!(first.shares_storage_with(&source));
        assert!(!second.shares_storage_with(&source));
        assert!(!second.shares_storage_with(&first));
        assert_eq!(
            second.capacity(),
            None,
            "a derived column has no own buffer"
        );
    }

    /// A clone shares a derived column by pointer; writing through
    /// `column_mut` materializes the writer's copy and detaches it, leaving
    /// the sibling's derived column unchanged.
    #[test]
    fn writing_a_derived_column_materializes_and_detaches_it() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series =
            explicit_series(timestamps, 3600, ScheduleTimestampOrigin::SyntheticAnnual);
        let source = ScheduleColumn::from_values(vec![1.0, 2.0, 3.0, 4.0]);
        let idx = series
            .append_derived_column_lazy(
                "scaled",
                ScheduleColumn::scaled(&source, 2.0),
                ColumnAggregation::Mean,
            )
            .expect("the derived column appends");
        let sibling = series.clone();

        series.column_mut(idx).expect("the derived column")[0] = 9.0;

        assert_eq!(series.columns[idx].get(0), 9.0);
        assert_eq!(
            sibling.columns[idx].get(0),
            2.0,
            "the sibling keeps the derived value"
        );
        assert!(
            !series.columns[idx].shares_storage_with(&sibling.columns[idx]),
            "the written column detached from the clone"
        );
        assert_eq!(
            series.columns[idx].capacity(),
            Some(series.columns[idx].len())
        );
    }

    #[test]
    #[should_panic(expected = "index out of range for ScheduleColumn")]
    fn constant_columns_reject_reads_past_their_length() {
        let _ = ScheduleColumn::constant(0.0, 1).get(1);
    }

    #[test]
    fn resampling_computes_lazy_columns_like_materialized_columns() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let mut series = explicit_series(
            timestamps,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let source_values = [0.1, -0.0, 1.5, 3.0];
        let scale = 2.5;
        series.columns[0] =
            ScheduleColumn::scaled(&ScheduleColumn::from_values(source_values.to_vec()), scale);

        let upsampled = series.resample(1800).expect("the lazy column upsamples");
        assert!(
            upsampled.columns[0].shares_storage_with(&series.columns[0]),
            "the compact zero-order hold shares the lazy column"
        );
        for (row, source) in source_values.iter().enumerate() {
            assert_eq!(
                upsampled.columns[0].get(row).to_bits(),
                (source * scale).to_bits()
            );
        }

        let downsampled = series.resample(7200).expect("the lazy column downsamples");
        let expected: Vec<f64> = source_values
            .chunks(2)
            .map(|chunk| chunk.iter().map(|value| value * scale).sum::<f64>() / 2.0)
            .collect();
        assert_eq!(downsampled.columns[0].len(), expected.len());
        for (row, expected) in expected.iter().enumerate() {
            assert_eq!(
                downsampled.columns[0].get(row).to_bits(),
                expected.to_bits(),
                "row {row}: downsampling evaluates the lazy values in source order"
            );
        }
    }

    /// The parser shrinks every materialized column to its exact length when
    /// the row estimate is exact, too high, or too low.
    #[test]
    fn parsed_columns_carry_no_excess_capacity() {
        let bom = concat!(
            "\u{FEFF}Time,Load (kW)\n",
            "2021-01-01T00:00:00-07:00,1.5\n",
            "2021-01-01T00:15:00-07:00,2.5\n",
        );
        let crlf = concat!(
            "Time,Load (kW)\r\n",
            "2021-01-01T00:00:00-07:00,1.5\r\n",
            "2021-01-01T00:15:00-07:00,2.5\r\n",
        );
        let multiline = concat!(
            "Time,\"Load\n(kW)\"\n",
            "2021-01-01T00:00:00-07:00,\"1.5\n\"\n",
            "2021-01-01T00:15:00-07:00,2.5\n",
        );
        let no_final_newline = concat!(
            "Time,Load (kW)\n",
            "2021-01-01T00:00:00-07:00,1.5\n",
            "2021-01-01T00:15:00-07:00,2.5",
        );
        for (label, csv) in [
            ("BOM", bom),
            ("CRLF", crlf),
            ("multiline", multiline),
            ("no final newline", no_final_newline),
        ] {
            let series = parse_schedule_csv_str(csv, &[], None, None)
                .unwrap_or_else(|err| panic!("{label}: the schedule parses: {err}"));
            assert!(!series.columns.is_empty(), "{label}: has columns");
            assert_eq!(
                series.timestamps.capacity(),
                series.timestamps.len(),
                "{label}: timestamps must be shrunk to their length"
            );
            for (name, column) in series.column_names.iter().zip(&series.columns) {
                assert_eq!(
                    column.capacity(),
                    Some(column.len()),
                    "{label}: column '{name}' must be shrunk to its length"
                );
            }
        }
    }

    #[test]
    fn index_only_csv_is_synthetic_annual() {
        let mut csv = String::from("load\n");
        for _ in 0..8760 {
            csv.push_str("1.0\n");
        }
        let series =
            parse_schedule_csv_str(&csv, &[], None, None).expect("an index-only CSV parses");
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::SyntheticAnnual
        );
        assert!(!series.has_explicit_timestamps());
    }

    #[test]
    fn uniformly_naive_csv_is_explicit_local_naive() {
        let csv = [
            "timestamp,load",
            "2021-01-01 00:00:00,1.0",
            "2021-01-01 01:00:00,2.0",
        ]
        .join("\n");
        let series = parse_schedule_csv_str(&csv, &[], Some(&weather_meta()), None)
            .expect("a naive CSV localizes through the weather fallback");
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::ExplicitLocalNaive
        );
        assert!(series.has_explicit_timestamps());
    }

    #[test]
    fn offset_aware_csv_is_explicit_offset_aware() {
        let series = parse_schedule_csv_str(&schedule_csv_15min_with_tz(), &[], None, None)
            .expect("an offset-aware CSV parses");
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::ExplicitOffsetAware
        );
        assert!(series.has_explicit_timestamps());
    }

    #[test]
    fn varying_explicit_offsets_stay_offset_aware() {
        let csv = [
            "timestamp,load",
            "2021-11-07 00:00:00-06:00,1.0",
            "2021-11-07 01:00:00-07:00,2.0",
        ]
        .join("\n");
        let series = parse_schedule_csv_str(&csv, &[], None, None)
            .expect("rows with different explicit offsets are valid");
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::ExplicitOffsetAware
        );
    }

    #[test]
    fn mixed_offset_and_naive_rows_are_rejected_before_cadence_inference() {
        let csv = [
            "timestamp,load",
            "2021-01-01 00:00:00-07:00,1.0",
            "2021-01-01 01:00:00,2.0",
            "2021-01-01 03:00:00,3.0",
        ]
        .join("\n");
        let (_dir, path) = write_temp_csv(&csv);
        let err = parse_schedule_csv(&path, &[], Some(&weather_meta()), None)
            .expect_err("a file mixing offset-aware and naive rows must fail closed");
        assert!(
            matches!(err, ScheduleError::Parse(_)),
            "the mixed conventions take precedence over the non-uniform UTC cadence: {err}"
        );
        assert!(
            err.to_string().contains("mixes timestamps"),
            "the error names the defect: {err}"
        );
    }

    #[test]
    fn resample_propagates_timestamp_origin_in_every_branch() {
        for origin in [
            ScheduleTimestampOrigin::SyntheticAnnual,
            ScheduleTimestampOrigin::ExplicitLocalNaive,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        ] {
            let start = parse_fixed("2021-01-01T00:00:00-07:00");

            // No-op clone.
            let quarter_hourly: Vec<_> =
                (0..4).map(|i| start + Duration::minutes(15 * i)).collect();
            let source = explicit_series(quarter_hourly, 900, origin);
            let no_op = source.resample(900).expect("a no-op resample clones");
            assert_eq!(no_op.timestamp_origin, origin);
            assert_eq!(no_op.len(), 4, "the no-op branch clones the rows");

            // Compact held-row upsample: stamps aligned to their own step, so the
            // rows are held and their own step is unchanged.
            let compact = source.resample(60).expect("a compact upsample works");
            assert_eq!(compact.timestamp_origin, origin);
            assert_eq!(compact.len(), 4, "the compact branch holds its rows");
            assert_eq!(compact.source_step_secs, 900);

            // Materialized upsample: a stamp unaligned to its own step spills, so
            // the sub-steps are expanded into their own rows.
            let half_hour = parse_fixed("2021-01-01T00:30:00-07:00");
            let hourly: Vec<_> = (0..4).map(|i| half_hour + Duration::hours(i)).collect();
            let unaligned = explicit_series(hourly, 3600, origin);
            let materialized = unaligned
                .resample(900)
                .expect("a materialized upsample works");
            assert_eq!(materialized.timestamp_origin, origin);
            assert_eq!(materialized.len(), 16, "the materialized branch expands");
            assert_eq!(materialized.source_step_secs, 900);

            // Downsample.
            let minutely: Vec<_> = (0..10).map(|i| start + Duration::minutes(i)).collect();
            let fine = explicit_series(minutely, 60, origin);
            let downsampled = fine.resample(300).expect("a downsample works");
            assert_eq!(downsampled.timestamp_origin, origin);
            assert_eq!(downsampled.len(), 2, "the downsample branch aggregates");
            assert_eq!(downsampled.source_step_secs, 300);
        }
    }

    #[test]
    fn coverage_warning_is_none_for_synthetic_annual() {
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let series = explicit_series(
            vec![start, start + Duration::hours(1)],
            3600,
            ScheduleTimestampOrigin::SyntheticAnnual,
        );
        let run_start = parse_fixed("2030-01-01T00:00:00-07:00");
        assert!(
            series
                .coverage_warning(run_start, run_start + Duration::days(1))
                .is_none(),
            "a synthetic annual table always covers a run"
        );
    }

    #[test]
    fn coverage_warning_is_none_for_empty_series_and_non_positive_span() {
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let empty = explicit_series(
            Vec::new(),
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        assert!(
            empty
                .coverage_warning(start, start + Duration::hours(1))
                .is_none()
        );

        let series = explicit_series(
            vec![start, start + Duration::hours(1)],
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        assert!(series.coverage_warning(start, start).is_none());
        assert!(
            series
                .coverage_warning(start, start - Duration::hours(1))
                .is_none()
        );
    }

    #[test]
    fn coverage_warning_is_none_when_the_range_is_covered() {
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let end_exclusive = start + Duration::hours(2);
        let rows = vec![start, start + Duration::hours(1)];

        let offset_aware = explicit_series(
            rows.clone(),
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        assert!(
            offset_aware
                .coverage_warning(start, end_exclusive)
                .is_none(),
            "the whole half-open span is covered"
        );
        assert!(
            offset_aware
                .coverage_warning(
                    start + Duration::minutes(30),
                    end_exclusive - Duration::minutes(30)
                )
                .is_none(),
            "a strict subset is covered"
        );

        let naive = explicit_series(rows, 3600, ScheduleTimestampOrigin::ExplicitLocalNaive);
        assert!(
            naive.coverage_warning(start, end_exclusive).is_none(),
            "a naive table's wall-clock span covers the run"
        );
    }

    #[test]
    fn coverage_warning_names_the_uncovered_offset_aware_range() {
        let start = parse_fixed("2023-01-01T00:00:00-07:00");
        let series = explicit_series(
            vec![start, start + Duration::hours(1)],
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let warning = series
            .coverage_warning(
                parse_fixed("2023-01-02T00:00:00-07:00"),
                parse_fixed("2023-01-03T00:00:00-07:00"),
            )
            .expect("an uncovered run warns");
        assert_eq!(&*warning.source, "schedule");
        assert!(
            warning.message.contains("2023-01-01") && warning.message.contains("2023-01-02"),
            "the warning names both half-open ranges: {}",
            warning.message
        );
        assert!(
            warning.message.contains("cyclic"),
            "the warning states the cyclic wrap: {}",
            warning.message
        );
        assert!(
            !warning.message.contains("different offset"),
            "a matching offset adds no mismatch hint: {}",
            warning.message
        );
    }

    #[test]
    fn coverage_warning_detects_a_run_starting_before_the_schedule() {
        let start = parse_fixed("2023-01-01T00:00:00-07:00");
        for origin in [
            ScheduleTimestampOrigin::ExplicitLocalNaive,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        ] {
            let series = explicit_series(vec![start, start + Duration::hours(1)], 3600, origin);
            let warning = series
                .coverage_warning(start - Duration::minutes(30), start + Duration::minutes(30));
            assert!(
                warning.is_some(),
                "a run beginning before the first row is uncovered for {origin:?}"
            );
        }
    }

    #[test]
    fn coverage_warning_uses_the_half_open_span_of_a_held_row_upsample() {
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let rows: Vec<_> = (0..4).map(|i| start + Duration::minutes(15 * i)).collect();
        let source = explicit_series(rows, 900, ScheduleTimestampOrigin::ExplicitOffsetAware);
        let upsampled = source.resample(60).expect("a compact upsample works");
        let end_exclusive = start + Duration::hours(1);
        assert!(
            upsampled.coverage_warning(start, end_exclusive).is_none(),
            "the held rows keep the source's half-open span"
        );
        assert!(
            upsampled
                .coverage_warning(end_exclusive, end_exclusive + Duration::hours(1))
                .is_some(),
            "past the span warns"
        );
    }

    #[test]
    fn coverage_warning_uses_the_half_open_span_of_a_materialized_upsample() {
        let start = parse_fixed("2021-01-01T00:30:00-07:00");
        let rows: Vec<_> = (0..4).map(|i| start + Duration::hours(i as i64)).collect();
        let source = explicit_series(rows, 3600, ScheduleTimestampOrigin::ExplicitOffsetAware);
        let upsampled = source.resample(900).expect("a materialized upsample works");
        let end_exclusive = start + Duration::hours(4);
        assert!(
            upsampled.coverage_warning(start, end_exclusive).is_none(),
            "the expanded rows keep the source's half-open span"
        );
        assert!(
            upsampled
                .coverage_warning(end_exclusive, end_exclusive + Duration::hours(1))
                .is_some(),
            "past the span warns"
        );
    }

    #[test]
    fn coverage_warning_uses_the_half_open_span_of_a_downsample() {
        let start = parse_fixed("2021-01-01T00:00:00-07:00");
        let rows: Vec<_> = (0..10).map(|i| start + Duration::minutes(i)).collect();
        let source = explicit_series(rows, 60, ScheduleTimestampOrigin::ExplicitOffsetAware);
        let downsampled = source.resample(300).expect("a downsample works");
        let end_exclusive = start + Duration::minutes(10);
        assert!(
            downsampled.coverage_warning(start, end_exclusive).is_none(),
            "the aggregated rows keep the source's half-open span"
        );
        assert!(
            downsampled
                .coverage_warning(end_exclusive, end_exclusive + Duration::minutes(5))
                .is_some(),
            "past the span warns"
        );
    }

    #[test]
    fn coverage_warning_compares_local_wall_clock_for_naive_csvs() {
        // A naive CSV localized with a ResStock `WeatherMeta` `0.0` placeholder:
        // the rows carry a UTC offset but the run is anchored at the site's
        // -07:00. The naive comparison ignores the placeholder, so the run is
        // covered even though the UTC instants differ by seven hours.
        let csv = [
            "timestamp,load",
            "2021-01-01 00:00:00,1.0",
            "2021-01-01 01:00:00,2.0",
        ]
        .join("\n");
        let mut meta = weather_meta();
        meta.timezone_offset_h = 0.0;
        let series = parse_schedule_csv_str(&csv, &[], Some(&meta), None)
            .expect("the naive CSV parses with the placeholder offset");
        assert_eq!(
            series.timestamp_origin,
            ScheduleTimestampOrigin::ExplicitLocalNaive
        );

        let run_start = parse_fixed("2021-01-01T00:00:00-07:00");
        let run_end = parse_fixed("2021-01-01T02:00:00-07:00");
        assert!(
            series.coverage_warning(run_start, run_end).is_none(),
            "the local wall-clock comparison is immune to the placeholder offset"
        );
    }

    #[test]
    fn coverage_warning_notes_leap_year_drift_across_years() {
        let start = parse_fixed("2023-01-01T00:00:00-07:00");
        let series = explicit_series(
            vec![start, start + Duration::hours(1)],
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let warning = series
            .coverage_warning(
                parse_fixed("2024-06-01T00:00:00-07:00"),
                parse_fixed("2024-06-02T00:00:00-07:00"),
            )
            .expect("an uncovered cross-year run warns");
        assert!(
            warning.message.contains("leap"),
            "the warning notes the leap-year drift: {}",
            warning.message
        );
    }

    #[test]
    fn coverage_checks_handle_the_latest_parseable_timestamp() {
        let offset = FixedOffset::east_opt(0).expect("UTC is valid");
        let last = DateTime::<chrono::Utc>::MAX_UTC.with_timezone(&offset);
        let first = last - Duration::hours(1);
        let aware_csv = format!(
            "timestamp,load\n{},1.0\n{},2.0\n",
            first.format("%Y-%m-%d %H:%M:%S%:z"),
            last.format("%Y-%m-%d %H:%M:%S%:z")
        );
        let naive_csv = format!(
            "timestamp,load\n{},1.0\n{},2.0\n",
            first.format("%Y-%m-%d %H:%M:%S"),
            last.format("%Y-%m-%d %H:%M:%S")
        );
        let meta = WeatherMeta {
            timezone_offset_h: 0.0,
            ..weather_meta()
        };

        for (csv, fallback) in [(aware_csv, None), (naive_csv, Some(&meta))] {
            let (_dir, path) = write_temp_csv(&csv);
            let series = parse_schedule_csv(
                &path,
                &[],
                fallback,
                Some((first, first + Duration::minutes(30))),
            )
            .expect("coverage validation accepts the latest representable timestamps");
            assert!(
                series
                    .coverage_warning(first, first + Duration::minutes(30))
                    .is_none(),
                "the run is inside the table's span for {:?}",
                series.timestamp_origin
            );
            let warning = series
                .coverage_warning(first - Duration::minutes(30), first + Duration::minutes(30))
                .expect("a run starting before the table still warns");
            assert!(
                warning.message.contains("3600"),
                "the warning names the mathematical end beyond the representable range: {}",
                warning.message
            );

            let err = parse_schedule_csv(
                &path,
                &[],
                fallback,
                Some((first - Duration::minutes(30), first + Duration::minutes(30))),
            )
            .expect_err("a run starting before the table still fails coverage validation");
            let shown = err.to_string();
            assert!(shown.contains("missing start coverage"), "{shown}");
            assert!(!shown.contains("missing end coverage"), "{shown}");
        }
    }

    #[test]
    fn coverage_warning_hints_at_an_offset_mismatch() {
        // The CSV's first row and the run start share a wall clock but carry
        // different offsets, so the run's UTC start is past the table's end.
        let csv = [
            "timestamp,load",
            "2021-01-01 00:00:00-06:00,1.0",
            "2021-01-01 00:30:00-06:00,2.0",
        ]
        .join("\n");
        let series =
            parse_schedule_csv_str(&csv, &[], None, None).expect("the offset-aware CSV parses");
        let run_start = parse_fixed("2021-01-01T00:00:00-07:00");
        let warning = series
            .coverage_warning(run_start, run_start + Duration::hours(1))
            .expect("the offset-mismatched run warns");
        assert!(
            warning.message.contains("different offset"),
            "the warning hints at the offset mismatch: {}",
            warning.message
        );
    }

    #[test]
    fn parses_rfc4180_quoted_multiline_fields_and_escaped_quotes() {
        let csv = concat!(
            "Time,\"Clothes\nWasher \"\"Main\"\" (kW)\",\"HVAC\nHeating (C)\"\n",
            "\"2021-01-01T00:00:00-07:00\",\"0.1\n\",20.0\n",
            "2021-01-01T00:15:00-07:00,0.2,20.5\n",
        );
        let series = parse_schedule_csv_str(
            csv,
            &["Clothes Washer \"Main\" (kW)", "HVAC Heating (C)"],
            None,
            None,
        )
        .expect("RFC 4180 quoted multiline fields and escaped quotes should parse");

        assert_eq!(series.len(), 2);
        assert_eq!(series.source_step_secs, 900);
        assert_eq!(
            series.column_names,
            vec!["Clothes Washer \"Main\" (kW)", "HVAC Heating (C)"]
        );
        assert_eq!(
            series
                .get_value("Clothes Washer \"Main\" (kW)", 0)
                .expect("first row value"),
            0.1
        );
        assert_eq!(
            series
                .get_value("Clothes Washer \"Main\" (kW)", 1)
                .expect("second row value"),
            0.2
        );
        assert_eq!(
            series
                .get_value("HVAC Heating (C)", 0)
                .expect("first row hvac"),
            20.0
        );
    }

    #[test]
    fn parses_utf8_bom_prefixed_schedule_csv() {
        let csv = concat!(
            "\u{FEFF}Time,Load (kW)\n",
            "2021-01-01T00:00:00-07:00,1.5\n",
            "2021-01-01T00:15:00-07:00,2.5\n",
        );
        let series = parse_schedule_csv_str(csv, &["Load (kW)"], None, None)
            .expect("UTF-8 BOM prefixed schedule CSV should parse");

        assert_eq!(series.len(), 2);
        assert_eq!(series.source_step_secs, 900);
        assert_eq!(series.column_names, vec!["Load (kW)"]);
        assert_eq!(series.get_value("Load (kW)", 0).expect("row 0"), 1.5);
        assert_eq!(series.get_value("Load (kW)", 1).expect("row 1"), 2.5);
    }

    #[test]
    fn rejects_an_unterminated_quoted_field() {
        // The quote swallows every later line to end of input.
        let mid_file = concat!("load\n", "\"1.0\n", "2.0\n");
        let err = parse_schedule_csv_str(mid_file, &[], None, None)
            .expect_err("an unterminated quote must be rejected");
        assert!(
            err.to_string().contains("unterminated quoted field"),
            "the error names the defect: {err}"
        );

        // The final field's closing quote is missing at end of input, which
        // `csv-core` would otherwise close silently.
        let final_field = concat!(
            "Time,Load (kW)\n",
            "2021-01-01T00:00:00-07:00,0.1\n",
            "2021-01-01T00:15:00-07:00,\"0.2",
        );
        let err = parse_schedule_csv_str(final_field, &[], None, None)
            .expect_err("a truncated final quoted value must be rejected");
        assert!(
            err.to_string().contains("unterminated quoted field"),
            "the error names the defect: {err}"
        );

        // A blank line before the unterminated field must not hide it.
        let after_blank = concat!("load\n", "\n", "\"1.0\n");
        let err = parse_schedule_csv_str(after_blank, &[], None, None)
            .expect_err("a blank line must not hide an unterminated quote");
        assert!(
            err.to_string().contains("unterminated quoted field"),
            "the error names the defect: {err}"
        );

        let crlf_with_trailing_blank = concat!(
            "Time,Load (kW)\r\n",
            "2021-01-01T00:00:00-07:00,0.1\r\n",
            "2021-01-01T00:15:00-07:00,\"0.2\r\n",
            " \t\r\n",
        );
        let err = parse_schedule_csv_str(crlf_with_trailing_blank, &[], None, None)
            .expect_err("CRLF and trailing whitespace must not hide a truncated quote");
        assert!(
            err.to_string().contains("unterminated quoted field"),
            "the error names the defect: {err}"
        );
    }

    #[test]
    fn accepts_a_closed_quoted_final_field_at_each_record_boundary() {
        for csv in [
            concat!(
                "Time,Load (kW)\n",
                "2021-01-01T00:00:00-07:00,0.1\n",
                "2021-01-01T00:15:00-07:00,\"0.2\"",
            ),
            concat!(
                "Time,Load (kW)\n",
                "2021-01-01T00:00:00-07:00,0.1\n",
                "2021-01-01T00:15:00-07:00,\"0.2\"\n",
            ),
            concat!(
                "Time,Load (kW)\r\n",
                "2021-01-01T00:00:00-07:00,0.1\r\n",
                "2021-01-01T00:15:00-07:00,\"0.2\"\r\n",
            ),
            concat!(
                "Time,Load (kW)\r\n",
                "2021-01-01T00:00:00-07:00,0.1\r\n",
                "2021-01-01T00:15:00-07:00,\"0.2\"\r\n",
                " \t\r\n",
            ),
        ] {
            let series = parse_schedule_csv_str(csv, &["Load (kW)"], None, None)
                .expect("a closed final quoted field is valid at every record boundary");
            assert_eq!(series.len(), 2);
            assert_eq!(series.get_value("Load (kW)", 1).expect("final value"), 0.2);
        }
    }

    #[test]
    fn parses_a_bom_before_blank_lines_and_crlf_records() {
        let csv = concat!(
            "\u{FEFF}\r\n",
            " \t\r\n",
            "Time,\"Load\r\n(kW)\"\r\n",
            "2021-01-01T00:00:00-07:00,1.5\r\n",
            "2021-01-01T00:15:00-07:00,2.5\r\n",
        );
        let series = parse_schedule_csv_str(csv, &["Load (kW)"], None, None)
            .expect("a BOM, leading blank lines, and CRLF records should compose");

        assert_eq!(series.column_names, vec!["Load (kW)"]);
        assert_eq!(series.len(), 2);
        assert_eq!(series.get_value("Load (kW)", 1).expect("final value"), 2.5);
    }

    #[test]
    fn rejects_rows_with_the_wrong_column_count() {
        let too_few = ["Time,Load (kW)", "2021-01-01T00:00:00-07:00"].join("\n");
        let err = parse_schedule_csv_str(&too_few, &[], None, None)
            .expect_err("a short row must be rejected");
        assert_eq!(
            err.to_string(),
            "schedule parse error: row 2: expected 2 columns, found 1"
        );

        let too_many = ["Time,Load (kW)", "2021-01-01T00:00:00-07:00,0.1,extra"].join("\n");
        let err = parse_schedule_csv_str(&too_many, &[], None, None)
            .expect_err("a long row must be rejected");
        assert_eq!(
            err.to_string(),
            "schedule parse error: row 2: expected 2 columns, found 3"
        );
    }

    /// A malformed row's `row {n}` diagnostic names its physical 1-based
    /// line on CRLF input too, including when a blank line sits between the
    /// header and the offending row: the reader consumes the previous
    /// terminator's remainder and the blank line with the next record, so a
    /// position-based line would lag behind.
    #[test]
    fn rejects_crlf_rows_at_their_physical_line() {
        let short_row = "Time,Load (kW)\r\n2021-01-01T00:00:00-07:00\r\n";
        let err = parse_schedule_csv_str(short_row, &[], None, None)
            .expect_err("a short CRLF row must be rejected");
        assert_eq!(
            err.to_string(),
            "schedule parse error: row 2: expected 2 columns, found 1"
        );

        let after_blank = "Time,Load (kW)\r\n\r\n2021-01-01T00:00:00-07:00\r\n";
        let err = parse_schedule_csv_str(after_blank, &[], None, None)
            .expect_err("a short CRLF row behind a blank line must be rejected");
        assert_eq!(
            err.to_string(),
            "schedule parse error: row 3: expected 2 columns, found 1"
        );
    }

    #[test]
    fn skips_blank_lines_but_keeps_a_quoted_whitespace_field() {
        // Leading, interior, and trailing blank and whitespace-only lines
        // are ignored, matching the previous line-oriented parser.
        let csv = concat!(
            "\n",
            "Time,Load (kW)\n",
            "\n",
            "2021-01-01T00:00:00-07:00,1.0\n",
            "   \n",
            "2021-01-01T00:15:00-07:00,2.0\n",
            "  \n",
        );
        let series = parse_schedule_csv_str(csv, &[], None, None)
            .expect("blank and whitespace-only lines are ignored");
        assert_eq!(series.len(), 2);

        // A quoted whitespace-only field is data, not a blank line: it is read
        // and rejected as an unparseable value rather than silently skipped.
        let quoted_blank = "load\n\"   \"\n1.0\n";
        let err = parse_schedule_csv_str(quoted_blank, &[], None, None)
            .expect_err("a quoted whitespace field is a data row");
        assert!(
            err.to_string().contains("failed to parse value"),
            "the quoted field reaches the value parse: {err}"
        );
    }

    /// `line_at_with_comment` resolves the record's physical line when the
    /// offset sits on a terminator run, at the start of a comment, or after
    /// several alternating comment and blank lines, across LF, CRLF and
    /// standalone CR terminators. Offsets match the positions `csv-core`
    /// reports for comment-aware readers (end of the previous record's
    /// terminator).
    #[test]
    fn line_at_with_comment_resolves_comment_prefixed_records() {
        // (name, source, byte offset reported by the reader, expected line)
        let cases: &[(&str, &str, u64, u64)] = &[
            ("lf comment", "h\n#c\nr\n", 2, 3),
            ("crlf comment", "h\r\n#c\r\nr\r\n", 2, 3),
            ("standalone cr", "h\rr\r", 2, 2),
            ("blank lines", "h\n\nr\n", 1, 3),
            ("consecutive comments", "h\n#c\n#d\nr\n", 2, 4),
            ("comment between blanks", "h\n#c\n\n#d\nr\n", 2, 5),
            ("trailing comment without newline", "h\n#tail", 2, 2),
            // `csv-core` leaves a comment only at a line feed, so the
            // carriage return does not end it and the following line is
            // still comment content.
            ("cr-terminated comment", "h\r#c\rr\r\nx\n", 2, 4),
        ];
        for (name, source, offset, expected) in cases {
            let lines = PhysicalLineIndex::new(source.as_bytes());
            assert_eq!(
                lines.line_at_with_comment(*offset, b'#'),
                *expected,
                "case {name}: source {source:?} offset {offset}"
            );
        }
    }

    /// The index agrees with the positions a comment-aware `csv::Reader`
    /// reports for every record, so a reader can map each record straight to
    /// its physical line.
    #[test]
    fn line_at_with_comment_matches_comment_aware_reader_positions() {
        let cases: &[(&str, &str, &[u64])] = &[
            ("lf", "h\n#c\nr1\nr2\n", &[1, 3, 4]),
            ("bom before comment", "\u{FEFF}#c\r\nh\r\nr1\r\n", &[2, 3]),
            ("crlf", "h\r\n#c\r\nr1\r\nr2\r\n", &[1, 3, 4]),
            ("standalone cr", "h\rr1\rr2\r", &[1, 2, 3]),
            ("blank then comment", "h\n\n#c\nr1\n", &[1, 4]),
            ("consecutive comments", "h\n#c\n#d\nr1\n", &[1, 4]),
            (
                "quoted multiline before comments",
                "h\n\"multi\nline\"\r\n#c\r\n\r\nr1\n",
                &[1, 2, 6],
            ),
            ("cr-terminated comment", "h\r#c\rr\r\nx\n", &[1, 4]),
        ];
        for (name, source, expected) in cases {
            let lines = PhysicalLineIndex::new(source.as_bytes());
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .comment(Some(b'#'))
                .from_reader(source.as_bytes());
            let mut record = csv::StringRecord::new();
            let mut physical_lines = Vec::new();
            while reader.read_record(&mut record).expect("read record") {
                let position = record.position().expect("record position");
                physical_lines.push(lines.line_at_with_comment(position.byte(), b'#'));
            }
            assert_eq!(physical_lines, *expected, "case {name}: source {source:?}");
        }
    }
}

#[cfg(test)]
mod memory_estimation_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use chrono::{DateTime, FixedOffset};

    use super::{
        ColumnAggregation, ScheduleColumn, ScheduleColumnLifecycle, ScheduleTimeSeries,
        ScheduleTimestampOrigin,
    };

    fn series(rows: usize, columns: usize) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid timestamp");
        let timestamps: Vec<DateTime<FixedOffset>> = (0..rows)
            .map(|i| start + chrono::Duration::minutes(i as i64))
            .collect();
        let names: Vec<String> = (0..columns).map(|i| format!("column_{i}")).collect();
        let column_index = names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), i))
            .collect::<HashMap<_, _>>();
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: names,
            columns: (0..columns)
                .map(|_| ScheduleColumn::from_values(vec![0.0; rows]))
                .collect(),
            column_index,
            source_step_secs: 900,
            column_aggregations: vec![ColumnAggregation::Mean; columns],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: ScheduleColumnLifecycle::default(),
        }
    }

    #[test]
    fn schedule_estimator_is_positive_and_monotonic() {
        let empty = series(0, 0);
        let small = series(4, 1);
        let large = series(96, 4);
        assert!(empty.estimated_memory_bytes() > 0);
        assert!(small.estimated_memory_bytes() > empty.estimated_memory_bytes());
        assert!(large.estimated_memory_bytes() > small.estimated_memory_bytes());
    }

    #[test]
    fn schedule_estimator_counts_both_derived_column_sources() {
        let mut schedule = series(4, 1);
        let before = schedule.estimated_memory_bytes();
        let left = ScheduleColumn::from_values(vec![1.0; 4]);
        let right = ScheduleColumn::from_values(vec![2.0; 4]);
        schedule.columns[0] = ScheduleColumn::scaled_sum_div(&left, 1.0, &right, 1.0, 2.0);

        assert!(
            schedule.estimated_memory_bytes() >= before + 4 * std::mem::size_of::<f64>(),
            "a two-source derived column must count both retained source vectors"
        );
    }
}
