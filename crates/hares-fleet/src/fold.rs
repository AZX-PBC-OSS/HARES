//! The streaming ordered fleet fold.
//!
//! The fleet's result fold streams per-home reduced tables into one
//! running aggregate under a memory bound: a home's result in the fold is
//! its reduced period table (the `fleet` report's batches fed through a
//! [`PeriodReducer`] and dropped), never its frame, and at most one
//! chunk's home results are alive at once. The fold visits homes in the
//! fleet's entry order across every chunk, so the accumulation order per
//! cell is the entry order: the same sequence of floating-point
//! operations the collect-then-aggregate fold performed, which is what
//! keeps every fleet number bitwise equal to its parent commit's.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use arrow::array::{
    Array, Float64Builder, Int64Builder, StringBuilder, TimestampMillisecondBuilder,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, FixedOffset, TimeZone};
use hares_input::Frequency;
use hares_input::{Selection, classify_sample_weight};
use hares_output::callback::{BatchCallback, BatchContext, CallbackError};
use hares_output::reduce::{
    PeriodCalendar, PeriodReducer, PeriodRow, ReduceError, TimeRule, mode_winner,
};
use hares_types::Aggregation;

use crate::fleet::{FleetError, HomeStatus};
use crate::memory::{FleetMemoryUsage, MemoryBudget};

/// The fleet's declared time alignment: the calendar the homes'
/// reductions bucket onto and the rows the fold aligns by. The decision's
/// reference zone is a fixed UTC offset, because HARES output time is
/// naive local standard time with no daylight saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    /// Rows align by the period's start instant: every home's reduction
    /// buckets on the declared offset's period boundaries, whatever its
    /// own site offset, and the labels are that instant's wall clock at
    /// the declared offset, a naive `Timestamp` (B-12).
    Instant(FixedOffset),
    /// Rows align by the naive local period start: every home reduces on
    /// its own local calendar and the labels are the local wall clock
    /// each folded home's step starts at, a naive `Timestamp`.
    LocalClock,
}

/// The aggregate's row alignment: the keys the buckets are filed under
/// and the labels they render as. The fleet's declared alignment decides,
/// or, undeclared, the homes' shared site offset keeps today's instant
/// keys and the labels in the homes' local wall clock. Every label is a
/// naive local `Timestamp(Millisecond, None)` at the period's start
/// (`09-numeric-fixes.md` B-12): the instant keys render at the
/// alignment's offset (a declared reference zone, or the homes' shared
/// site offset), the local keys are the wall clock itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FoldRows {
    /// Buckets keyed by the period's start instant; labels render the
    /// instant's wall clock at the offset, naive (the declared reference
    /// zone under a declared alignment, the homes' shared site offset
    /// under the undeclared single-offset default).
    Instant(FixedOffset),
    /// Buckets keyed by the naive local period start; labels are that
    /// wall clock, because the homes share no offset and the row is the
    /// local time each folded home's step starts at.
    LocalClock,
}

/// The fleet's report request: the variable selection, the reporting
/// frequency the fold reduces onto, and the fleet's
/// [`hares_input::HealthPolicy`], which is applied to every home's run.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetReport {
    /// The variable selection every home's `fleet` report carries,
    /// restricted to the home's catalogue.
    pub selection: Selection,
    /// The frequency the fleet's products are bucketed at.
    pub frequency: Frequency,
    /// The fleet's health policy, applied to every home's run.
    pub health_policy: hares_input::HealthPolicy,
}

/// The fleet's coverage weights, by home status.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Coverage {
    /// Every home's weight.
    pub weight_total: f64,
    /// The `ok` homes' weight.
    pub weight_ok: f64,
    /// The `degraded` homes' weight: homes that finished but carry a
    /// warning or a health event. Never part of `weight_ok`.
    pub weight_degraded: f64,
    /// The `failed` homes' weight.
    pub weight_failed: f64,
}

/// The declared code a value carries, or `None` when it is no code in
/// the label table: finite, integral, below the label count. The same
/// in-range rule the reporting reducer's Mode applies to a step value.
fn mode_code(value: f64, labels: usize) -> Option<usize> {
    (value.is_finite() && value >= 0.0 && value.fract() == 0.0 && (value as usize) < labels)
        .then_some(value as usize)
}

/// One home's row of the fleet result: the identity, the run's status and
/// the fold bookkeeping.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeResult {
    /// The home's building id.
    pub bldg_id: i64,
    /// The home's weight.
    pub weight: f64,
    /// The run's status.
    pub status: HomeStatus,
    /// Why the home was degraded or failed; `None` for an `ok` home.
    pub reason: Option<String>,
    /// Steps the home ran (the run's configured step count); 0 for a home
    /// that failed to build or run.
    pub steps: u64,
    /// Aggregate periods in which the home entered the fold.
    pub periods_folded: usize,
    /// The run's metrics, when the home's config requested them.
    pub metrics: Option<hares_core::RunMetrics>,
    /// The run's energy-closure telemetry: the closure residual and gross
    /// flux the run reported and the warm-up days it ran. `None` for a home
    /// that failed to build or run (no run, no account).
    pub closure: Option<HomeClosureTelemetry>,
    /// The run's own health counters: the structured degradation record
    /// the status string is classified from. `None` for a home that
    /// failed to build or run.
    pub health: Option<hares_core::RunHealth>,
}

/// One home's energy-closure telemetry, carried on its [`HomeResult`] row:
/// the two quantities the fleet's residual distribution reads (the run's
/// integrated residual and the gross flux it denominates against) and the
/// warm-up days the run replayed before its horizon.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HomeClosureTelemetry {
    /// The run's integrated thermal-balance residual, in Wh (signed).
    pub residual_wh: f64,
    /// The run's integrated gross flux, in Wh: the residual's ppm
    /// denominator.
    pub gross_wh: f64,
    /// Warm-up days the run replayed to convergence (or gave up at);
    /// `None` when the run's warm-up was disabled.
    pub warmup_days_run: Option<u32>,
}

impl HomeClosureTelemetry {
    /// The home's residual in parts per million of its own gross flux; 0.0
    /// when the run carried no gross flux (a ppm of nothing is defined as
    /// nothing).
    #[must_use]
    pub fn residual_ppm_of_gross(&self) -> f64 {
        if self.gross_wh == 0.0 {
            0.0
        } else {
            self.residual_wh / self.gross_wh * 1e6
        }
    }
}

/// The fleet's energy-closure telemetry: the per-home residuals'
/// distribution (mean and p99, nearest-rank, over the signed values, in
/// Wh and in ppm of each home's own gross flux) and the warm-up days-run
/// per dwelling (the histogram over the homes that ran a warm-up, plus the
/// count of homes whose warm-up was disabled). Built by
/// [`FleetResult::energy_closure_telemetry`] from the per-home rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FleetClosureTelemetry {
    /// Homes whose runs reported a closure account.
    pub homes_reported: usize,
    /// Mean of the homes' signed residuals, in Wh: the fleet's average bias
    /// direction.
    pub residual_wh_mean: f64,
    /// The signed residuals' 99th percentile, in Wh, nearest-rank: the tail
    /// the fleet's worst homes carry.
    pub residual_wh_p99: f64,
    /// Mean of the homes' residuals in ppm of their own gross flux.
    pub residual_ppm_mean: f64,
    /// The residuals' 99th percentile in ppm of each home's own gross
    /// flux, nearest-rank.
    pub residual_ppm_p99: f64,
    /// Warm-up days-run histogram over the homes that ran a warm-up:
    /// days-run → homes.
    pub warmup_days_run: BTreeMap<u32, usize>,
    /// Homes whose warm-up was disabled (no days-run to report).
    pub warmup_disabled_homes: usize,
}

/// The fleet's result: the aggregate, the covered weight behind it, the
/// homes table and the coverage weights.
#[derive(Debug, Clone)]
pub struct FleetResult {
    /// The weighted fleet timeseries: `Time` (a naive local
    /// `Timestamp(Millisecond, None)` at each period's start, B-12) then
    /// one `Float64` column per folded variable.
    pub aggregate: RecordBatch,
    /// The weight behind each aggregate cell: `Time` then the same
    /// variable columns.
    pub covered_weight: RecordBatch,
    /// One row per home, in entry order.
    pub homes: Vec<HomeResult>,
    /// The homes' weights by status.
    pub coverage: Coverage,
    /// The `ok` homes' count: a degraded or failed home is never a
    /// success.
    pub n_succeeded: usize,
    /// The largest number of home results held at once, bounded by the
    /// chunk size by construction.
    pub peak_live_home_results: usize,
    /// The accounted-memory budget the run was admitted under, retained so
    /// [`Self::memory_usage`] reports its configured ceiling and reserve.
    pub(crate) memory_budget: Option<MemoryBudget>,
}

impl FleetResult {
    /// The homes table as a batch: one row per home, in entry order, with
    /// the run metrics' columns when any home requested them.
    #[must_use]
    pub fn homes_table(&self) -> RecordBatch {
        homes_batch(&self.homes)
    }

    /// The final result's accounted memory usage beside a fresh diagnostic
    /// process-memory reading.
    ///
    /// A finished result retains no shared inputs, live homes, fold cells or
    /// checkpoint transients, so those components are zero and
    /// `live_home_count` is zero. `result_bytes` is the actual retained
    /// result: the aggregate and covered-weight Arrow buffers plus the
    /// retained legacy [`HomeResult`] rows. The configured per-dwelling
    /// charge, budget ceiling and fixed reserve are preserved. The
    /// `process_memory` read happens here on demand and never participates
    /// in admission.
    #[must_use]
    pub fn memory_usage(&self) -> FleetMemoryUsage {
        let result_bytes = batches_retained_bytes(&self.aggregate, &self.covered_weight)
            .saturating_add(homes_vec_retained_bytes(&self.homes));
        crate::memory::finished_memory_usage(self.homes.len(), self.memory_budget, result_bytes)
    }

    /// The fleet's energy-closure telemetry: the residual distribution
    /// (mean, p99) and the warm-up days-run per dwelling, folded from the
    /// per-home rows. `None` when no home's run reported a closure account
    /// (every home failed to build or run).
    ///
    /// The percentile is nearest-rank over the sorted signed values: the
    /// `ceil(0.99·n)`-th smallest home residual. The fold allocates one
    /// transient `Vec` per statistic, bounded by the homes row count that
    /// is already resident; nothing per-home is held beyond it.
    #[must_use]
    pub fn energy_closure_telemetry(&self) -> Option<FleetClosureTelemetry> {
        let reported: Vec<&HomeClosureTelemetry> = self
            .homes
            .iter()
            .filter_map(|home| home.closure.as_ref())
            .collect();
        // No home reported an account: the fleet has none.
        reported.first()?;
        let mut residual_wh: Vec<f64> = reported.iter().map(|c| c.residual_wh).collect();
        let mut residual_ppm: Vec<f64> =
            reported.iter().map(|c| c.residual_ppm_of_gross()).collect();
        residual_wh.sort_by(|a, b| a.total_cmp(b));
        residual_ppm.sort_by(|a, b| a.total_cmp(b));
        let n = reported.len();
        // Nearest-rank p99: the ceil(0.99·n)-th smallest, 1-indexed.
        let p99_index = ((0.99_f64 * n as f64).ceil() as usize).saturating_sub(1);
        let sum = |values: &[f64]| values.iter().sum::<f64>();
        let mut warmup_days_run = BTreeMap::new();
        let mut warmup_disabled_homes = 0usize;
        for closure in &reported {
            match closure.warmup_days_run {
                Some(days) => *warmup_days_run.entry(days).or_insert(0) += 1,
                None => warmup_disabled_homes += 1,
            }
        }
        Some(FleetClosureTelemetry {
            homes_reported: n,
            residual_wh_mean: sum(&residual_wh) / n as f64,
            residual_wh_p99: residual_wh[p99_index],
            residual_ppm_mean: sum(&residual_ppm) / n as f64,
            residual_ppm_p99: residual_ppm[p99_index],
            warmup_days_run,
            warmup_disabled_homes,
        })
    }
}

/// The fleet rules of a report schema field, by the variable's declared
/// kind: the schema builders write the declaration's `kind`, over-time
/// `aggregation` and `across_homes` tags into the field metadata, and
/// both stages read them.
///
/// An Enum-kind column (its label count in the field's metadata, which
/// the schema builders write beside the unit) folds by Mode in both
/// stages, whatever its unit string: the mode columns' unit is the
/// dimensionless `-`, so no unit string identifies them. Over time the
/// rule is the reporting reducer's own Mode (the most frequent code, ties
/// to the lowest code), fed the enum's label count so it can count per
/// code; across homes the fold reads the same label count and takes the
/// code with the greatest summed weight. The across-homes rule returned
/// for an Enum column is therefore inert (the fold reads the label count
/// instead).
///
/// Every other declared field: over time the variable's declared
/// aggregation (an energy or a quantity declared `Sum` sums over time, a
/// running total takes its last value); across homes, energy and power
/// the weighted sum, temperature, ratio and state the weighted mean, a
/// quantity its declared across-homes rule.
///
/// A field without the declared-kind metadata is a contract violation:
/// [`FleetError::UndeclaredKind`] names it. The schema builders write
/// the tag for every catalogue variable, so a field without one is
/// hand-built, and the fold refuses to guess its rules from the column
/// name.
pub(crate) const MAX_ENUM_LABELS: usize = 65_536;

/// Parses and bounds one field's `enum_labels` metadata count: a positive
/// integer no larger than [`MAX_ENUM_LABELS`]. Invalid or unreasonable counts
/// fail closed as [`FleetError::MalformedShardFragment`] rather than reaching
/// an unchecked reserve.
pub(crate) fn parse_enum_labels_count(text: &str) -> Result<usize, FleetError> {
    let labels = text
        .parse::<usize>()
        .map_err(|_| FleetError::MalformedShardFragment {
            message: format!("enum_labels metadata {text:?} is not a valid label count"),
        })?;
    if labels == 0 || labels > MAX_ENUM_LABELS {
        return Err(FleetError::MalformedShardFragment {
            message: format!(
                "enum_labels metadata count {labels} is outside the supported 1..={MAX_ENUM_LABELS} range"
            ),
        });
    }
    Ok(labels)
}

pub(crate) fn field_fleet_rules(
    field: &Field,
) -> Result<(TimeRule, hares_types::AcrossHomes), FleetError> {
    if let Some(labels) = field.metadata().get("enum_labels") {
        let labels = parse_enum_labels_count(labels)?;
        return Ok((
            TimeRule {
                aggregation: Aggregation::Mode,
                enum_codes: Some(labels),
            },
            hares_types::AcrossHomes::Mean,
        ));
    }
    if let Some(kind) = field
        .metadata()
        .get("kind")
        .and_then(|tag| hares_types::VariableKind::from_tag(tag.as_str()))
    {
        let over_time = field
            .metadata()
            .get("aggregation")
            .and_then(|tag| hares_types::Aggregation::from_tag(tag.as_str()))
            .unwrap_or(Aggregation::Mean);
        let across = match &kind {
            hares_types::VariableKind::Energy | hares_types::VariableKind::Power => {
                hares_types::AcrossHomes::Sum
            }
            hares_types::VariableKind::Temperature
            | hares_types::VariableKind::Ratio
            | hares_types::VariableKind::State => hares_types::AcrossHomes::Mean,
            hares_types::VariableKind::Quantity { .. } => field
                .metadata()
                .get("across_homes")
                .and_then(|tag| hares_types::AcrossHomes::from_tag(tag.as_str()))
                .unwrap_or(hares_types::AcrossHomes::Sum),
            // The label count above identifies an Enum column; the fold
            // reads it, so the returned across-homes rule is inert.
            hares_types::VariableKind::Enum { .. } => hares_types::AcrossHomes::Mean,
        };
        return Ok((
            TimeRule {
                aggregation: over_time,
                enum_codes: None,
            },
            across,
        ));
    }
    Err(FleetError::UndeclaredKind {
        name: field.name().clone(),
    })
}

/// One cell's running sums: the weighted values and the covered weight,
/// accumulated home by home in entry order. An Enum column's cell carries
/// the summed weight per code instead of a value sum: the folded cell is
/// the code with the greatest summed weight, never a mean over codes.
#[derive(Debug, Clone, Default)]
struct Cell {
    sum_vw: f64,
    weight: f64,
    /// The summed weight per code for an Enum column (empty for every
    /// other kind), sized to the column's label count at the first vote.
    counts: Vec<f64>,
}

/// Bytes of one heap buffer, saturating at `u64::MAX`.
fn buffer_bytes(capacity: usize) -> u64 {
    u64::try_from(capacity).unwrap_or(u64::MAX)
}

/// Bytes of one Arrow [`Field`] clone: the inline struct, its name string,
/// and the metadata map's entries and strings.
pub(crate) fn field_retained_bytes(field: &Field) -> u64 {
    let mut bytes = u64::try_from(std::mem::size_of::<Field>()).unwrap_or(u64::MAX);
    bytes = bytes.saturating_add(buffer_bytes(field.name().capacity()));
    let metadata = field.metadata();
    bytes = bytes.saturating_add(
        u64::try_from(metadata.capacity())
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::try_from(std::mem::size_of::<(String, String)>()).unwrap_or(0)),
    );
    for (key, value) in metadata {
        bytes = bytes
            .saturating_add(buffer_bytes(key.capacity()))
            .saturating_add(buffer_bytes(value.capacity()));
    }
    bytes
}

/// Bytes retained by a vector of fields and its owned field contents.
pub(crate) fn fields_retained_bytes(fields: &[Field], capacity: usize) -> u64 {
    let mut bytes = buffer_bytes(capacity)
        .saturating_mul(u64::try_from(std::mem::size_of::<Field>()).unwrap_or(u64::MAX));
    for field in fields {
        bytes = bytes.saturating_add(field_retained_bytes(field));
    }
    bytes
}

/// Conservative bytes for one home's reduced period table: the map's entry
/// containers plus each bucket's value vector capacity.
pub(crate) fn reduced_table_retained_bytes(table: &BTreeMap<i64, Vec<Option<f64>>>) -> u64 {
    let entry_overhead = u64::try_from(std::mem::size_of::<i64>())
        .unwrap_or(0)
        .saturating_add(u64::try_from(std::mem::size_of::<Vec<Option<f64>>>()).unwrap_or(0))
        .saturating_add(64);
    let mut bytes = 0u64;
    for values in table.values() {
        bytes =
            bytes
                .saturating_add(entry_overhead)
                .saturating_add(buffer_bytes(values.capacity()).saturating_mul(
                    u64::try_from(std::mem::size_of::<Option<f64>>()).unwrap_or(0),
                ));
    }
    bytes
}

/// Heap allocations owned by a string-keyed scalar metrics map.
fn string_f64_map_heap_bytes(map: &BTreeMap<String, f64>) -> u64 {
    let entry_overhead = u64::try_from(std::mem::size_of::<(String, f64)>())
        .unwrap_or(u64::MAX)
        .saturating_add(64);
    map.iter().fold(0u64, |bytes, (key, _)| {
        bytes
            .saturating_add(entry_overhead)
            .saturating_add(buffer_bytes(key.capacity()))
    })
}

/// Heap allocations owned by a run's scalar and per-zone metrics maps.
pub(crate) fn run_metrics_heap_bytes(metrics: &hares_core::RunMetrics) -> u64 {
    let entry_overhead = u64::try_from(std::mem::size_of::<(
        String,
        hares_output::metrics::ZoneMetrics,
    )>())
    .unwrap_or(u64::MAX)
    .saturating_add(64);
    let mut bytes = string_f64_map_heap_bytes(&metrics.total_energy_kwh.per_end_use)
        .saturating_add(string_f64_map_heap_bytes(
            &metrics.peak_power_kw.per_end_use,
        ));
    for (key, zone) in &metrics.zone_metrics {
        bytes = bytes
            .saturating_add(entry_overhead)
            .saturating_add(buffer_bytes(key.capacity()))
            .saturating_add(buffer_bytes(zone.zone_key.capacity()))
            .saturating_add(buffer_bytes(zone.display_name.capacity()));
    }
    bytes
}

/// Heap allocations owned by a run's health vectors and warm-up residuals.
pub(crate) fn run_health_heap_bytes(health: &hares_core::RunHealth) -> u64 {
    let mut bytes = buffer_bytes(health.energy_closure.zones.capacity()).saturating_mul(
        u64::try_from(std::mem::size_of::<hares_core::ZoneClosureRow>()).unwrap_or(u64::MAX),
    );
    if let hares_core::WarmupOutcome::Ran {
        residuals: Some(residuals),
        ..
    } = &health.warmup
    {
        bytes = bytes.saturating_add(
            buffer_bytes(residuals.failing_zones.capacity()).saturating_mul(
                u64::try_from(std::mem::size_of::<hares_core::WarmupZoneResiduals>())
                    .unwrap_or(u64::MAX),
            ),
        );
        for zone in &residuals.failing_zones {
            bytes = bytes.saturating_add(
                buffer_bytes(zone.failed_checks.capacity()).saturating_mul(
                    u64::try_from(std::mem::size_of::<hares_core::WarmupCheck>())
                        .unwrap_or(u64::MAX),
                ),
            );
        }
    }
    bytes
}

/// The heap allocations owned by one retained [`HomeResult`] row beyond the
/// inline `size_of::<HomeResult>()` slot: its status/reason strings, per-zone
/// metrics, and run-health vectors.
pub(crate) fn home_result_row_heap_bytes(home: &HomeResult) -> u64 {
    let mut bytes = 0u64;
    if let Some(reason) = &home.reason {
        bytes = bytes.saturating_add(buffer_bytes(reason.capacity()));
    }
    match &home.status {
        HomeStatus::Ok => {}
        HomeStatus::Degraded(reason) | HomeStatus::Failed(reason) => {
            bytes = bytes.saturating_add(buffer_bytes(reason.capacity()));
        }
    }
    if let Some(metrics) = &home.metrics {
        bytes = bytes.saturating_add(run_metrics_heap_bytes(metrics));
    }
    if let Some(health) = &home.health {
        bytes = bytes.saturating_add(run_health_heap_bytes(health));
    }
    bytes
}

/// Bytes retained by a fleet result's row vector, including its exact
/// capacity and every row's owned heap.
pub(crate) fn homes_vec_retained_bytes(homes: &Vec<HomeResult>) -> u64 {
    let mut bytes = buffer_bytes(homes.capacity())
        .saturating_mul(u64::try_from(std::mem::size_of::<HomeResult>()).unwrap_or(u64::MAX));
    for home in homes {
        bytes = bytes.saturating_add(home_result_row_heap_bytes(home));
    }
    bytes
}

/// The two final Arrow tables' actual array memory.
fn batches_retained_bytes(aggregate: &RecordBatch, covered_weight: &RecordBatch) -> u64 {
    let aggregate = u64::try_from(aggregate.get_array_memory_size()).unwrap_or(u64::MAX);
    let covered = u64::try_from(covered_weight.get_array_memory_size()).unwrap_or(u64::MAX);
    aggregate.saturating_add(covered)
}

/// The capacity Rust's `Vec` growth would allocate for `required` elements.
fn grown_capacity<T>(old_capacity: usize, required: usize) -> usize {
    if required <= old_capacity {
        return old_capacity;
    }
    let min_non_zero = if std::mem::size_of::<T>() == 1 {
        8
    } else if std::mem::size_of::<T>() <= 1024 {
        4
    } else {
        1
    };
    old_capacity
        .saturating_mul(2)
        .max(required)
        .max(min_non_zero)
}

fn capacity_growth_bytes<T>(old_capacity: usize, new_capacity: usize) -> u64 {
    buffer_bytes(new_capacity.saturating_sub(old_capacity))
        .saturating_mul(u64::try_from(std::mem::size_of::<T>()).unwrap_or(0))
}

fn grown_buffer_capacity_bytes<T>(old_capacity: usize, required: usize) -> u64 {
    capacity_growth_bytes::<T>(old_capacity, grown_capacity::<T>(old_capacity, required))
}

/// The Arrow primitive builder's default initial value-buffer capacity, in
/// elements (`PrimitiveBuilder::new` starts `Vec::with_capacity(1024)`).
const ARROW_BUILDER_INITIAL_CAPACITY: usize = 1024;

/// The values-buffer bytes a fresh primitive builder retains after appending
/// `rows` rows: its initial 1024-element capacity, doubled by `Vec` growth
/// until it covers the rows.
fn projected_primitive_values_bytes(rows: usize) -> u64 {
    let capacity = grown_capacity::<f64>(ARROW_BUILDER_INITIAL_CAPACITY, rows);
    buffer_bytes(capacity)
        .saturating_mul(u64::try_from(std::mem::size_of::<f64>()).unwrap_or(u64::MAX))
}

/// Conservative null-bitmap buffer capacity for `rows` rows when a column
/// materializes nulls: `NullBufferBuilder` starts a 1024-bit (128-byte)
/// bitmap capacity and grows geometrically from there.
fn projected_null_buffer_bytes(rows: usize) -> u64 {
    let required = rows.div_ceil(8);
    let mut capacity = ARROW_BUILDER_INITIAL_CAPACITY / 8;
    while capacity < required {
        capacity = capacity.saturating_mul(2);
    }
    buffer_bytes(capacity).saturating_mul(2)
}

/// The array struct, offsets and value-buffer capacity a fresh UTF-8 builder
/// retains after appending `rows` strings totaling `value_bytes` bytes.
fn projected_string_array_bytes(rows: usize, value_bytes: usize) -> u64 {
    let offsets = grown_capacity::<i32>(ARROW_BUILDER_INITIAL_CAPACITY + 1, rows.saturating_add(1));
    let values = grown_capacity::<u8>(ARROW_BUILDER_INITIAL_CAPACITY, value_bytes);
    u64::try_from(std::mem::size_of::<arrow::array::StringArray>())
        .unwrap_or(u64::MAX)
        .saturating_add(capacity_growth_bytes::<i32>(0, offsets))
        .saturating_add(buffer_bytes(values))
}

/// Ensures an Enum column's code-count vector can hold `labels` entries
/// without an allocation panic or a misclassified budget failure.
fn ensure_enum_counts(counts: &mut Vec<f64>, labels: usize) -> Result<(), FleetError> {
    if counts.len() < labels {
        counts.try_reserve(labels - counts.len()).map_err(|_| {
            FleetError::MalformedShardFragment {
                message: format!("enum label count {labels} cannot allocate its code-count vector"),
            }
        })?;
        counts.resize(labels, 0.0);
    }
    Ok(())
}

/// The running aggregate the fold streams home results into.
#[derive(Debug)]
pub(crate) struct FleetFold {
    /// The row alignment the buckets render as.
    rows: FoldRows,
    /// The folded variables' fields: the union of the folding homes'
    /// report schemas, in order of first appearance in entry order.
    columns: Vec<Field>,
    /// The across-homes rule per column.
    rules: Vec<hares_types::AcrossHomes>,
    /// The label count per column for an Enum column (`None` for every
    /// other kind): the across-homes fold of an Enum column takes the
    /// code with the greatest summed weight, so it needs the code space.
    enum_labels: Vec<Option<usize>>,
    /// Per bucket, per column, the running sums.
    cells: BTreeMap<i64, Vec<Cell>>,
    /// The buckets every folding home has a row for: the aggregate's rows.
    intersection: BTreeSet<i64>,
    /// Homes folded so far (a nonempty reduced table each).
    folded: usize,
}

impl Default for FleetFold {
    fn default() -> Self {
        Self::new(FoldRows::Instant(
            FixedOffset::east_opt(0).expect("a zero offset is representable"),
        ))
    }
}

impl FleetFold {
    pub(crate) fn new(rows: FoldRows) -> Self {
        Self {
            rows,
            columns: Vec::new(),
            rules: Vec::new(),
            enum_labels: Vec::new(),
            cells: BTreeMap::new(),
            intersection: BTreeSet::new(),
            folded: 0,
        }
    }

    /// Folds one home's reduced table into the running aggregate, in entry
    /// order. The columns are the union of the folding homes' variables in
    /// order of first appearance; a variable a home does not declare gets
    /// neither value nor weight from it. Each cell adds `v * w` and `w`
    /// for the home (an Enum column's cell the code's weight and `w`):
    /// the operations and their order the collect-then-aggregate fold
    /// performed.
    ///
    /// # Errors
    ///
    /// [`FleetError::InvalidAggregationWeight`] for a weight that is not
    /// finite and non-negative: the primary ingestion boundaries validate
    /// weights already, so this is the defense-in-depth the aggregate
    /// carried.
    pub(crate) fn fold_home(
        &mut self,
        index: usize,
        weight: f64,
        fields: &[Field],
        table: &BTreeMap<i64, Vec<Option<f64>>>,
    ) -> Result<(), FleetError> {
        if classify_sample_weight(weight) == hares_input::SampleWeightClass::Invalid {
            return Err(FleetError::InvalidAggregationWeight {
                index,
                value: weight,
            });
        }
        if table.is_empty() {
            return Ok(());
        }
        if self.folded == 0 {
            self.intersection = table.keys().copied().collect();
        } else {
            self.intersection
                .retain(|bucket| table.contains_key(bucket));
        }
        let old_columns_len = self.columns.len();
        for field in fields {
            let (over_time, across) = field_fleet_rules(field)?;
            if let Some(slot) = self
                .columns
                .iter()
                .position(|column| column.name() == field.name())
            {
                if let Some(labels) = over_time.enum_codes
                    && self.enum_labels[slot].is_none_or(|current| labels > current)
                {
                    self.enum_labels[slot] = Some(labels);
                    self.columns[slot] = field.clone();
                    for cells in self.cells.values_mut() {
                        if let Some(cell) = cells.get_mut(slot) {
                            ensure_enum_counts(&mut cell.counts, labels)?;
                        }
                    }
                }
            } else {
                self.rules.push(across);
                self.enum_labels.push(over_time.enum_codes);
                self.columns.push(field.clone());
                tracing::debug!(
                    column = field.name().as_str(),
                    kind = ?field.metadata().get("kind"),
                    across = ?across,
                    enum_labels = ?over_time.enum_codes,
                    "the fleet fold takes the column's across-homes rule"
                );
            }
        }
        if self.columns.len() > old_columns_len {
            // Every existing bucket's cell vector follows the column union,
            // including buckets this home's table does not carry: a later
            // home may revisit an older bucket with no new column growth of
            // its own.
            for cells in self.cells.values_mut() {
                if cells.len() < self.columns.len() {
                    cells.resize(self.columns.len(), Cell::default());
                }
            }
        }
        self.folded += 1;
        for (&bucket, values) in table {
            let cells = self
                .cells
                .entry(bucket)
                .or_insert_with(|| vec![Cell::default(); self.columns.len()]);
            for (home_slot, value) in values.iter().enumerate() {
                let Some(value) = value else {
                    continue;
                };
                let field = &fields[home_slot];
                let slot = self
                    .columns
                    .iter()
                    .position(|column| column.name() == field.name())
                    .expect("the column is unioned above");
                let cell = &mut cells[slot];
                if let Some(labels) = self.enum_labels[slot] {
                    // An Enum column: the home's reduced code votes with
                    // its weight, and a value that is no declared code
                    // votes nothing (no count, no weight), by the same
                    // rule the reducer applies to an out-of-range code.
                    if let Some(code) = mode_code(*value, labels) {
                        ensure_enum_counts(&mut cell.counts, labels)?;
                        cell.counts[code] += weight;
                        cell.weight += weight;
                    }
                } else {
                    cell.sum_vw += *value * weight;
                    cell.weight += weight;
                }
            }
        }
        Ok(())
    }

    /// Conservative growth in fold-retained bytes that folding one home
    /// would add, validated with the same weight and field-rule checks
    /// [`Self::fold_home`] performs, without mutating the fold.
    ///
    /// The projection covers the column/rule/label containers and field
    /// schema strings/metadata, the cell and bucket containers, and the enum
    /// count vectors, including a later home's mid-fold widening of existing
    /// enum columns and the resize of every existing bucket's count vector.
    pub(crate) fn projected_growth_bytes(
        &self,
        index: usize,
        weight: f64,
        fields: &[Field],
        table: &BTreeMap<i64, Vec<Option<f64>>>,
    ) -> Result<u64, FleetError> {
        if classify_sample_weight(weight) == hares_input::SampleWeightClass::Invalid {
            return Err(FleetError::InvalidAggregationWeight {
                index,
                value: weight,
            });
        }
        if table.is_empty() {
            return Ok(0);
        }
        let mut parsed_rules = Vec::with_capacity(fields.len());
        for field in fields {
            parsed_rules.push(field_fleet_rules(field)?);
        }
        let mut growth = 0u64;
        let old_columns_len = self.columns.len();
        let mut col_len = old_columns_len;
        let mut col_cap = self.columns.capacity();
        let mut rules_len = self.rules.len();
        let mut rules_cap = self.rules.capacity();
        let mut labels_len = self.enum_labels.len();
        let mut labels_cap = self.enum_labels.capacity();
        let mut final_labels = self.enum_labels.clone();
        let mut widened_existing: Vec<usize> = Vec::new();
        let mut new_names: Vec<&str> = Vec::new();
        let slot_of = |name: &str, new_names: &[&str]| -> Option<usize> {
            self.columns
                .iter()
                .position(|column| column.name() == name)
                .or_else(|| {
                    new_names
                        .iter()
                        .position(|candidate| *candidate == name)
                        .map(|position| old_columns_len + position)
                })
        };
        for (field, (over_time, _across)) in fields.iter().zip(parsed_rules.iter()) {
            let labels = over_time.enum_codes;
            match slot_of(field.name().as_str(), &new_names) {
                Some(slot) if slot < old_columns_len => {
                    if let Some(new_labels) = labels
                        && self.enum_labels[slot].is_none_or(|current| new_labels > current)
                    {
                        growth = growth.saturating_add(
                            field_retained_bytes(field)
                                .saturating_sub(field_retained_bytes(&self.columns[slot])),
                        );
                        final_labels[slot] = Some(new_labels);
                        if !widened_existing.contains(&slot) {
                            widened_existing.push(slot);
                        }
                    }
                }
                Some(_slot) => {
                    // A duplicate name inside one home's field list cannot
                    // occur in a real report schema; its later vote still
                    // fits the already-counted column container.
                }
                None => {
                    growth = growth
                        .saturating_add(grown_buffer_capacity_bytes::<Field>(col_cap, col_len + 1));
                    col_cap = grown_capacity::<Field>(col_cap, col_len + 1);
                    col_len += 1;
                    growth = growth.saturating_add(grown_buffer_capacity_bytes::<
                        hares_types::AcrossHomes,
                    >(rules_cap, rules_len + 1));
                    rules_cap =
                        grown_capacity::<hares_types::AcrossHomes>(rules_cap, rules_len + 1);
                    rules_len += 1;
                    growth = growth.saturating_add(grown_buffer_capacity_bytes::<Option<usize>>(
                        labels_cap,
                        labels_len + 1,
                    ));
                    labels_cap = grown_capacity::<Option<usize>>(labels_cap, labels_len + 1);
                    labels_len += 1;
                    growth = growth.saturating_add(field_retained_bytes(field));
                    final_labels.push(labels);
                    new_names.push(field.name().as_str());
                }
            }
        }
        // Mid-fold enum widening resizes every existing bucket's count
        // vector for the widened column before the incoming table is read.
        for &slot in &widened_existing {
            let required = final_labels[slot].unwrap_or(0);
            for cells in self.cells.values() {
                if let Some(cell) = cells.get(slot) {
                    growth = growth.saturating_add(grown_buffer_capacity_bytes::<f64>(
                        cell.counts.capacity(),
                        required,
                    ));
                }
            }
        }
        let final_columns_len = col_len;
        let grew = final_columns_len > old_columns_len;
        if grew {
            // Column growth resizes every existing bucket's cell vector,
            // whether or not this home's table visits that bucket.
            for cells in self.cells.values() {
                growth = growth.saturating_add(grown_buffer_capacity_bytes::<Cell>(
                    cells.capacity(),
                    final_columns_len,
                ));
            }
        }
        for (&bucket, values) in table {
            let existing_cells = self.cells.get(&bucket);
            let bucket_is_new = existing_cells.is_none();
            if bucket_is_new {
                growth = growth.saturating_add(
                    u64::try_from(std::mem::size_of::<i64>())
                        .unwrap_or(0)
                        .saturating_add(
                            u64::try_from(std::mem::size_of::<Vec<Cell>>()).unwrap_or(0),
                        )
                        .saturating_add(64),
                );
                growth = growth.saturating_add(
                    buffer_bytes(final_columns_len)
                        .saturating_mul(u64::try_from(std::mem::size_of::<Cell>()).unwrap_or(0)),
                );
            }
            for (home_slot, value) in values.iter().enumerate() {
                if value.is_none() {
                    continue;
                }
                let Some(field) = fields.get(home_slot) else {
                    continue;
                };
                let Some(slot) = slot_of(field.name().as_str(), &new_names) else {
                    continue;
                };
                let Some(labels) = final_labels.get(slot).copied().flatten() else {
                    continue;
                };
                if labels == 0 {
                    continue;
                }
                if !bucket_is_new && widened_existing.contains(&slot) {
                    continue;
                }
                if let Some(cells) = existing_cells
                    && slot < old_columns_len
                {
                    let (len, capacity) = cells
                        .get(slot)
                        .map_or((0, 0), |cell| (cell.counts.len(), cell.counts.capacity()));
                    if len < labels {
                        growth = growth
                            .saturating_add(grown_buffer_capacity_bytes::<f64>(capacity, labels));
                    }
                } else {
                    growth = growth.saturating_add(grown_buffer_capacity_bytes::<f64>(0, labels));
                }
            }
        }
        if self.folded == 0 {
            growth = growth.saturating_add(
                buffer_bytes(table.len()).saturating_mul(
                    u64::try_from(std::mem::size_of::<i64>())
                        .unwrap_or(0)
                        .saturating_add(64),
                ),
            );
        }
        Ok(growth)
    }

    /// Conservative bytes the two final Arrow tables would retain if
    /// [`Self::finish`] ran now, computed before the fold is consumed.
    pub(crate) fn projected_finish_tables_bytes(&self) -> u64 {
        let rows = self.intersection.len();
        let value_bytes = projected_primitive_values_bytes(rows);
        let time_bytes = projected_primitive_values_bytes(rows);
        let timestamp_overhead =
            u64::try_from(std::mem::size_of::<arrow::array::TimestampMillisecondArray>())
                .unwrap_or(u64::MAX);
        let float_overhead =
            u64::try_from(std::mem::size_of::<arrow::array::Float64Array>()).unwrap_or(u64::MAX);
        let mut aggregate = timestamp_overhead.saturating_add(time_bytes);
        let mut covered_weight = timestamp_overhead.saturating_add(time_bytes);
        for slot in 0..self.columns.len() {
            aggregate = aggregate
                .saturating_add(float_overhead)
                .saturating_add(value_bytes);
            let any_null = self.intersection.iter().any(|bucket| {
                self.cells
                    .get(bucket)
                    .and_then(|cells| cells.get(slot))
                    .is_none_or(|cell| cell.weight <= 0.0)
            });
            if any_null {
                aggregate = aggregate.saturating_add(projected_null_buffer_bytes(rows));
            }
            covered_weight = covered_weight
                .saturating_add(float_overhead)
                .saturating_add(value_bytes);
        }
        aggregate.saturating_add(covered_weight)
    }

    /// Closes the fold: the fleet result's aggregate and covered weight,
    /// and the count of aggregate periods. The rows are the periods every
    /// folding home has a row for; the columns are the union.
    pub(crate) fn finish(self) -> (RecordBatch, RecordBatch, usize) {
        if self.folded == 0 {
            // Nothing folded: the emptied tables carry the schema the
            // alignment labels (the `Time` type and its offset metadata).
            return (
                self.build_table(true, true),
                self.build_table(false, true),
                0,
            );
        }
        (
            self.build_table(true, true),
            self.build_table(false, true),
            self.intersection.len(),
        )
    }

    /// Closes the fold into schema-preserving zero-row aggregate and
    /// covered-weight tables: the fragment producer's zero-covered-weight
    /// publication keeps the folded columns without emitting value rows.
    pub(crate) fn finish_empty_schema(self) -> (RecordBatch, RecordBatch) {
        (
            self.build_table(true, false),
            self.build_table(false, false),
        )
    }

    /// Conservative retained bytes for the zero-row schema-preserving tables
    /// [`Self::finish_empty_schema`] builds.
    pub(crate) fn projected_empty_finish_tables_bytes(&self) -> u64 {
        let timestamp_overhead =
            u64::try_from(std::mem::size_of::<arrow::array::TimestampMillisecondArray>())
                .unwrap_or(u64::MAX);
        let float_overhead =
            u64::try_from(std::mem::size_of::<arrow::array::Float64Array>()).unwrap_or(u64::MAX);
        // Even with no rows, each fresh Arrow primitive builder retains its
        // initial value-buffer capacity after `finish`.
        let value_bytes = projected_primitive_values_bytes(0);
        let mut total = timestamp_overhead
            .saturating_add(value_bytes)
            .saturating_mul(2);
        total = total.saturating_add(
            float_overhead
                .saturating_add(value_bytes)
                .saturating_add(projected_null_buffer_bytes(1))
                .saturating_mul(
                    u64::try_from(self.columns.len())
                        .unwrap_or(u64::MAX)
                        .saturating_mul(2),
                ),
        );
        total
    }

    /// Builds one of the two per-period tables: the aggregate's cells by
    /// their across-homes rule, or the covered weight behind them. Both
    /// walk the intersection's buckets in ascending order and read the
    /// same running sums. The `Time` column is a naive
    /// `Timestamp(Millisecond, None)` at each period's start (B-12): the
    /// instant keys render at the alignment's offset's wall clock, the
    /// local keys are the wall clock itself, and the schema metadata
    /// records the offset (the declared reference zone, or the homes'
    /// shared site offset) whenever one offset applies.
    fn build_table(&self, aggregate: bool, include_rows: bool) -> RecordBatch {
        let mut timestamps = TimestampMillisecondBuilder::new();
        let mut builders: Vec<Float64Builder> = (0..self.columns.len())
            .map(|_| Float64Builder::new())
            .collect();
        let mut has_null = vec![false; self.columns.len()];

        for &bucket in self.intersection.iter().filter(|_| include_rows) {
            match self.rows {
                FoldRows::Instant(offset) => {
                    let Some(instant) = DateTime::from_timestamp(bucket, 0) else {
                        continue;
                    };
                    // The instant's wall clock at the offset, stamped
                    // naive: `timestamp_millis` on the shifted datetime
                    // would return the instant, not the label.
                    timestamps.append_value(
                        offset
                            .from_utc_datetime(&instant.naive_utc())
                            .naive_local()
                            .and_utc()
                            .timestamp_millis(),
                    );
                }
                FoldRows::LocalClock => {
                    let Some(instant) = DateTime::from_timestamp(bucket, 0) else {
                        continue;
                    };
                    timestamps.append_value(instant.naive_utc().and_utc().timestamp_millis());
                }
            }
            let cells = self.cells.get(&bucket).map_or(&[][..], Vec::as_slice);
            for (slot, builder) in builders.iter_mut().enumerate() {
                let Some(cell) = cells.get(slot) else {
                    has_null[slot] = true;
                    builder.append_null();
                    continue;
                };
                if !aggregate {
                    builder.append_value(cell.weight);
                    continue;
                }
                // A cell whose covered weight is zero is null, whatever
                // its rule.
                if cell.weight <= 0.0 {
                    has_null[slot] = true;
                    builder.append_null();
                } else if let Some(labels) = self.enum_labels[slot] {
                    // An Enum column folds to the code with the greatest
                    // summed weight, ties to the lowest code: the
                    // weighted Mode, never a mean over the codes.
                    builder.append_value(mode_winner(&cell.counts[..labels]) as f64);
                } else {
                    match self.rules[slot] {
                        hares_types::AcrossHomes::Sum => builder.append_value(cell.sum_vw),
                        hares_types::AcrossHomes::Mean => {
                            builder.append_value(cell.sum_vw / cell.weight);
                        }
                    }
                }
            }
        }

        let mut fields = vec![Field::new(
            "Time",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        )];
        // A partial Instant period can null a value even when the source
        // declaration is non-nullable; reflect the cells actually emitted.
        fields.extend(self.columns.iter().enumerate().map(|(slot, field)| {
            Field::new(
                field.name(),
                field.data_type().clone(),
                field.is_nullable() || has_null[slot],
            )
            .with_metadata(field.metadata().clone())
        }));
        let mut metadata = std::collections::HashMap::new();
        if let FoldRows::Instant(offset) = self.rows {
            metadata.insert(
                "hares:utc_offset_s".to_string(),
                offset.local_minus_utc().to_string(),
            );
        }
        let schema = Arc::new(Schema::new_with_metadata(fields, metadata));
        let mut arrays: Vec<Arc<dyn Array>> = Vec::with_capacity(self.columns.len() + 1);
        arrays.push(Arc::new(timestamps.finish()));
        for mut builder in builders {
            arrays.push(Arc::new(builder.finish()));
        }
        RecordBatch::try_new(schema, arrays).expect("the fold's table builds")
    }
}

/// One reduced period the home's reducer emitted: the naive local
/// wall-clock start (the calendar's own clock: the home's, or a declared
/// alignment's), the step count that fell in the period, the reduced
/// value per rule and the valid step count per rule.
#[derive(Debug, Clone)]
pub(crate) struct PeriodRowData {
    pub start_local_ms: i64,
    pub step_count: u32,
    pub values: Vec<f64>,
    pub valid_steps: Vec<u32>,
}

impl PeriodRowData {
    fn from_row(row: &PeriodRow<'_>) -> Self {
        Self {
            start_local_ms: row.start_local_ms,
            step_count: row.step_count,
            values: row.values.to_vec(),
            valid_steps: row.valid_steps.to_vec(),
        }
    }

    /// The period's values as the fold reads them: `None` where the rule
    /// carried no valid step. A null value contributes to neither the
    /// cell's weighted sum nor its weight.
    fn values(&self) -> Vec<Option<f64>> {
        self.values
            .iter()
            .zip(&self.valid_steps)
            .map(|(&value, &valid)| (valid > 0).then_some(value))
            .collect()
    }
}

/// One home's fold state: the period reducer the fleet owns and the rows
/// it emitted. Shared between the run's batch callback and the fold.
#[derive(Debug)]
pub(crate) struct HomeFoldState {
    frequency: Frequency,
    /// The home's step span in milliseconds: the partial-period rule's
    /// step.
    step_ms: i64,
    /// The offset in seconds subtracted from the reduced period's naive
    /// local start to key the fold's rows: the declared alignment's
    /// offset under `Instant` (the row's wall clock is the declared
    /// offset's), the home's own site offset under the undeclared
    /// single-offset default, zero under `LocalClock` (the naive local
    /// start itself).
    key_offset_s: i32,
    /// Whether the fleet declared an `Instant` alignment: a reduced
    /// period whose step count is below the period's full step count is
    /// null for the home, so an edge period some homes cover only in part
    /// carries a reduced covered weight.
    instant_aligned: bool,
    /// The period calendar the home's reducer buckets onto.
    calendar: PeriodCalendar,
    /// The reducer, built from the first batch's schema (the report's
    /// columns and their units).
    reducer: Option<PeriodReducer>,
    /// The rules, once known.
    rules: Option<Vec<TimeRule>>,
    /// The folded variables' fields, from the first batch's schema, the
    /// `Time` column excluded.
    fields: Option<Vec<Field>>,
    rows: Vec<PeriodRowData>,
}

impl HomeFoldState {
    pub(crate) fn new(alignment: &HomeFoldAlignment) -> Self {
        Self {
            frequency: alignment.frequency,
            step_ms: alignment.step_ms,
            key_offset_s: alignment.key_offset_s,
            instant_aligned: alignment.instant_aligned,
            calendar: alignment.calendar,
            reducer: None,
            rules: None,
            fields: None,
            rows: Vec::new(),
        }
    }

    /// Closes the home's reducer: the last partial period emits, and the
    /// reduced table is keyed by the alignment the fleet declared: the
    /// period's start instant (today's epoch key) or the naive local
    /// period start.
    pub(crate) fn finish(&mut self) -> (BTreeMap<i64, Vec<Option<f64>>>, Vec<Field>) {
        if let Some(reducer) = self.reducer.take() {
            reducer.finish(&mut |row| self.rows.push(PeriodRowData::from_row(&row)));
        }
        let fields = self.fields.clone().unwrap_or_default();
        let mut table = BTreeMap::new();
        let rows = std::mem::take(&mut self.rows);
        for row in rows {
            let naive_secs = DateTime::from_timestamp_millis(row.start_local_ms)
                .unwrap_or_else(|| {
                    panic!(
                        "local milliseconds {} out of the chrono range",
                        row.start_local_ms
                    )
                })
                .naive_utc()
                .and_utc()
                .timestamp();
            let values = if self.instant_aligned && self.period_is_partial(&row) {
                vec![None; row.values.len()]
            } else {
                row.values()
            };
            table.insert(naive_secs - i64::from(self.key_offset_s), values);
        }
        (table, fields)
    }

    /// Whether the home covers the period only in part: its step count,
    /// at the step the run ran, spans less than the period's full span on
    /// the calendar the reduction bucketed onto. A `RunPeriod` is never
    /// partial: the period is the run.
    fn period_is_partial(&self, row: &PeriodRowData) -> bool {
        let full_span_ms = match self.frequency {
            Frequency::Timestep | Frequency::RunPeriod => return false,
            Frequency::Minutes(every) => i64::from(every.get()) * 60_000,
            Frequency::Hourly => 3_600_000,
            Frequency::Daily => 86_400_000,
            Frequency::Monthly | Frequency::Annual => {
                let Some(time) = DateTime::from_timestamp_millis(row.start_local_ms) else {
                    return false;
                };
                let naive = time.naive_utc();
                use chrono::Datelike;
                let (start_year, start_month, next_year, next_month) = match self.frequency {
                    Frequency::Monthly => {
                        let month = naive.month();
                        let next_month = if month == 12 { 1 } else { month + 1 };
                        let next_year = if month == 12 {
                            naive.year() + 1
                        } else {
                            naive.year()
                        };
                        (naive.year(), month, next_year, next_month)
                    }
                    _ => (naive.year(), 1, naive.year() + 1, 1),
                };
                let midnight = |year: i32, month: u32| {
                    chrono::NaiveDate::from_ymd_opt(year, month, 1)
                        .expect("a real period start")
                        .and_hms_opt(0, 0, 0)
                        .expect("midnight")
                };
                (midnight(next_year, next_month) - midnight(start_year, start_month))
                    .num_milliseconds()
            }
        };
        i64::from(row.step_count) * self.step_ms < full_span_ms
    }
}

/// One home's fold alignment: the frequency and step the reduction and
/// the partial-period rule read, the period calendar the home's reducer
/// buckets onto, the offset in seconds the reduced rows are keyed by and
/// whether the fleet declared an `Instant` alignment.
#[derive(Debug, Clone)]
pub(crate) struct HomeFoldAlignment {
    pub frequency: Frequency,
    pub step_ms: i64,
    pub calendar: PeriodCalendar,
    pub key_offset_s: i32,
    pub instant_aligned: bool,
}

/// The batch callback the fleet attaches to every home's `fleet` report:
/// it feeds each delivered batch into the home's period reducer and drops
/// the batch, so a home's result in the fold is its reduced period table,
/// never its frame.
#[derive(Debug, Clone)]
pub(crate) struct ReducerFeed {
    state: Arc<Mutex<HomeFoldState>>,
}

impl ReducerFeed {
    pub(crate) fn new(state: Arc<Mutex<HomeFoldState>>) -> Self {
        Self { state }
    }
}

impl BatchCallback for ReducerFeed {
    fn on_batch(
        &mut self,
        _ctx: &BatchContext<'_>,
        batch: &RecordBatch,
    ) -> Result<(), CallbackError> {
        let mut state = self.state.lock().map_err(|poisoned| {
            CallbackError::new(format!("the home's fold state is poisoned: {poisoned}"))
        })?;
        if state.fields.is_none() {
            state.fields = Some(
                batch
                    .schema()
                    .fields()
                    .iter()
                    .skip(1)
                    .map(|field| field.as_ref().clone())
                    .collect(),
            );
        }
        if state.rules.is_none() {
            let rules: Vec<TimeRule> = state
                .fields
                .as_ref()
                .expect("fields set above")
                .iter()
                .map(|field| field_fleet_rules(field).map(|(over_time, _)| over_time))
                .collect::<Result<Vec<_>, FleetError>>()
                .map_err(|err| CallbackError::new(err.to_string()))?;
            for (field, rule) in state
                .fields
                .as_ref()
                .expect("fields set above")
                .iter()
                .zip(&rules)
            {
                tracing::debug!(
                    column = field.name().as_str(),
                    kind = ?field.metadata().get("kind"),
                    over_time = ?rule.aggregation,
                    enum_labels = ?rule.enum_codes,
                    "the home's fleet reducer takes the column's over-time rule"
                );
            }
            let calendar = state.calendar;
            let reducer = PeriodReducer::new(state.frequency, calendar, rules.clone())
                .map_err(|err| CallbackError::new(err.to_string()))?;
            state.rules = Some(rules);
            state.reducer = Some(reducer);
        }
        let mut reducer = state.reducer.take().expect("the reducer is built above");
        let mut closed: Vec<PeriodRowData> = Vec::new();
        let feed = reducer.push_batch(batch, &mut |row: PeriodRow<'_>| {
            closed.push(PeriodRowData::from_row(&row));
        });
        state.reducer = Some(reducer);
        feed.map_err(|err: ReduceError| CallbackError::new(err.to_string()))?;
        state.rows.extend(closed);
        Ok(())
    }
}

/// Conservative array memory for a homes table with `rows` rows and the
/// given optional-column state. This is the capacity model shared by the
/// legacy diagnostic table projection and the incremental row-builder
/// projection used by coordinator merge.
#[allow(clippy::too_many_arguments)]
fn projected_homes_table_bytes(
    rows: usize,
    any_metrics: bool,
    missing_metrics: bool,
    any_health: bool,
    missing_health: bool,
    status_bytes: usize,
    reason_bytes: usize,
    has_ok: bool,
) -> u64 {
    let int_columns = 3usize + if any_health { 8 } else { 0 };
    let float_columns = 1usize + if any_metrics { 2 } else { 0 } + if any_health { 1 } else { 0 };
    let primitive_values = projected_primitive_values_bytes(rows);
    let int_overhead =
        u64::try_from(std::mem::size_of::<arrow::array::Int64Array>()).unwrap_or(u64::MAX);
    let float_overhead =
        u64::try_from(std::mem::size_of::<arrow::array::Float64Array>()).unwrap_or(u64::MAX);
    let mut bytes = u64::try_from(int_columns)
        .unwrap_or(u64::MAX)
        .saturating_mul(int_overhead.saturating_add(primitive_values))
        .saturating_add(
            u64::try_from(float_columns)
                .unwrap_or(u64::MAX)
                .saturating_mul(float_overhead.saturating_add(primitive_values)),
        );
    if any_metrics && missing_metrics {
        bytes = bytes.saturating_add(projected_null_buffer_bytes(rows).saturating_mul(2));
    }
    if any_health && missing_health {
        bytes = bytes.saturating_add(projected_null_buffer_bytes(rows).saturating_mul(9));
    }
    bytes = bytes
        .saturating_add(projected_string_array_bytes(rows, status_bytes))
        .saturating_add(projected_string_array_bytes(rows, reason_bytes));
    if has_ok {
        bytes = bytes.saturating_add(projected_null_buffer_bytes(rows));
    }
    bytes
}

/// Conservative bytes for the homes table's non-Arrow row bookkeeping
/// (the entered-fold flags and stored period counts) that the row-builder
/// retains while streaming.
fn projected_homes_row_aux_bytes(rows: usize) -> u64 {
    u64::try_from(rows)
        .unwrap_or(u64::MAX)
        .saturating_mul(
            u64::try_from(std::mem::size_of::<bool>() + std::mem::size_of::<i64>())
                .unwrap_or(u64::MAX),
        )
        .saturating_add(16)
}

/// Conservative array memory for the diagnostic homes table, computed from
/// the rows before `homes_batch` allocates its Arrow builders. This uses the
/// same capacity model as [`FleetFold::projected_finish_tables_bytes`].
pub(crate) fn projected_homes_batch_bytes(homes: &[HomeResult]) -> u64 {
    let any_metrics = homes.iter().any(|home| home.metrics.is_some());
    let missing_metrics = homes.iter().any(|home| home.metrics.is_none());
    let any_health = homes.iter().any(|home| home.health.is_some());
    let missing_health = homes.iter().any(|home| home.health.is_none());
    let mut status_bytes = 0usize;
    let mut reason_bytes = 0usize;
    let mut has_ok = false;
    for home in homes {
        match &home.status {
            HomeStatus::Ok => {
                has_ok = true;
                status_bytes = status_bytes.saturating_add(2);
            }
            HomeStatus::Degraded(reason) => {
                status_bytes = status_bytes.saturating_add(8);
                reason_bytes = reason_bytes.saturating_add(reason.len());
            }
            HomeStatus::Failed(reason) => {
                status_bytes = status_bytes.saturating_add(6);
                reason_bytes = reason_bytes.saturating_add(reason.len());
            }
        }
    }
    projected_homes_table_bytes(
        homes.len(),
        any_metrics,
        missing_metrics,
        any_health,
        missing_health,
        status_bytes,
        reason_bytes,
        has_ok,
    )
}

/// The run-health columns of one homes table row, in schema order.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HomesHealthRow {
    pub(crate) counters: [u64; 8],
    pub(crate) discarded_state_energy_wh: f64,
}

impl HomesHealthRow {
    pub(crate) fn from_run_health(health: &hares_core::RunHealth) -> Self {
        Self {
            counters: [
                health.port_rollbacks,
                health.rejected_control_signals,
                health.clamped_actions,
                health.curve_index_clamps,
                health.fluid_payload_absences,
                health.evicted_actors,
                health.cross_tier_deadband_events,
                health.ideal_capacity_unsolved_steps,
            ],
            discarded_state_energy_wh: health.discarded_state_energy_wh,
        }
    }
}

/// One homes table row, independent of how the caller retained its source:
/// the legacy run's [`HomeResult`] or a fragment's `homes.arrow` row.
pub(crate) struct HomesTableRow<'a> {
    pub(crate) bldg_id: i64,
    pub(crate) weight: f64,
    pub(crate) status: &'a str,
    pub(crate) reason: Option<&'a str>,
    pub(crate) steps: u64,
    pub(crate) periods_folded: usize,
    pub(crate) entered_fold: bool,
    pub(crate) metrics: Option<(f64, f64)>,
    pub(crate) health: Option<HomesHealthRow>,
}

impl<'a> HomesTableRow<'a> {
    pub(crate) fn from_home_result(home: &'a HomeResult) -> Self {
        let (status, reason) = match &home.status {
            HomeStatus::Ok => ("ok", None),
            HomeStatus::Degraded(reason) => ("degraded", Some(reason.as_str())),
            HomeStatus::Failed(reason) => ("failed", Some(reason.as_str())),
        };
        Self {
            bldg_id: home.bldg_id,
            weight: home.weight,
            status,
            reason,
            steps: home.steps,
            periods_folded: home.periods_folded,
            entered_fold: home.periods_folded > 0,
            metrics: home.metrics.as_ref().map(|metrics| {
                (
                    metrics.total_energy_kwh.net_energy_kwh,
                    metrics.grid_interaction_metrics.peak_import_kw,
                )
            }),
            health: home.health.as_ref().map(HomesHealthRow::from_run_health),
        }
    }
}

/// The one homes-table row-builder shared by legacy [`homes_batch`] and the
/// coordinator's fragment merge. It appends rows as they arrive, backfills
/// the nullable metric/health columns when a later home first carries them,
/// and materializes the final batch with the fragment-only columns stripped.
pub(crate) struct HomesRowBuilder {
    bldg_ids: Int64Builder,
    weights: Float64Builder,
    statuses: StringBuilder,
    reasons: StringBuilder,
    steps: Int64Builder,
    total_energy: Option<Float64Builder>,
    peak_power: Option<Float64Builder>,
    health_counters: Option<[Int64Builder; 8]>,
    health_discarded: Option<Float64Builder>,
    entered_fold: Vec<bool>,
    periods_folded: Vec<i64>,
    rows: usize,
    status_bytes: usize,
    reason_bytes: usize,
    missing_metrics: bool,
    missing_health: bool,
    has_ok: bool,
}

impl HomesRowBuilder {
    pub(crate) fn new() -> Self {
        Self {
            bldg_ids: Int64Builder::new(),
            weights: Float64Builder::new(),
            statuses: StringBuilder::new(),
            reasons: StringBuilder::new(),
            steps: Int64Builder::new(),
            total_energy: None,
            peak_power: None,
            health_counters: None,
            health_discarded: None,
            entered_fold: Vec::new(),
            periods_folded: Vec::new(),
            rows: 0,
            status_bytes: 0,
            reason_bytes: 0,
            missing_metrics: false,
            missing_health: false,
            has_ok: false,
        }
    }

    /// Conservative bytes retained before the first row is appended: the
    /// base builders' initial capacities plus their row bookkeeping.
    pub(crate) fn projected_initial_bytes() -> u64 {
        projected_homes_table_bytes(0, false, false, false, false, 0, 0, false)
            .saturating_add(projected_homes_row_aux_bytes(0))
    }

    /// Conservative projection after appending `row`, computed before the
    /// row's builders allocate.
    pub(crate) fn projected_bytes_after(&self, row: &HomesTableRow<'_>) -> u64 {
        let rows = self.rows.saturating_add(1);
        let any_metrics = self.total_energy.is_some() || row.metrics.is_some();
        let missing_metrics = self.missing_metrics || row.metrics.is_none();
        let any_health = self.health_counters.is_some() || row.health.is_some();
        let missing_health = self.missing_health || row.health.is_none();
        let status_bytes = self.status_bytes.saturating_add(row.status.len());
        let reason_bytes = self
            .reason_bytes
            .saturating_add(row.reason.map_or(0, str::len));
        let has_ok = self.has_ok || row.status == "ok";
        projected_homes_table_bytes(
            rows,
            any_metrics,
            missing_metrics,
            any_health,
            missing_health,
            status_bytes,
            reason_bytes,
            has_ok,
        )
        .saturating_add(projected_homes_row_aux_bytes(rows))
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn push(&mut self, row: HomesTableRow<'_>) {
        self.bldg_ids.append_value(row.bldg_id);
        self.weights.append_value(row.weight);
        self.statuses.append_value(row.status);
        self.status_bytes = self.status_bytes.saturating_add(row.status.len());
        self.has_ok |= row.status == "ok";
        match row.reason {
            Some(reason) => {
                self.reasons.append_value(reason);
                self.reason_bytes = self.reason_bytes.saturating_add(reason.len());
            }
            None => self.reasons.append_null(),
        }
        self.steps
            .append_value(i64::try_from(row.steps).unwrap_or(i64::MAX));
        self.periods_folded
            .push(i64::try_from(row.periods_folded).unwrap_or(i64::MAX));
        self.entered_fold.push(row.entered_fold);
        match row.metrics {
            Some((total, peak)) => {
                if self.total_energy.is_none() {
                    let mut total_builder = Float64Builder::new();
                    let mut peak_builder = Float64Builder::new();
                    for _ in 0..self.rows {
                        total_builder.append_null();
                        peak_builder.append_null();
                    }
                    self.total_energy = Some(total_builder);
                    self.peak_power = Some(peak_builder);
                }
                self.total_energy
                    .as_mut()
                    .expect("metrics builders were created")
                    .append_value(total);
                self.peak_power
                    .as_mut()
                    .expect("metrics builders were created")
                    .append_value(peak);
            }
            None => {
                self.missing_metrics = true;
                if let (Some(total_builder), Some(peak_builder)) =
                    (self.total_energy.as_mut(), self.peak_power.as_mut())
                {
                    total_builder.append_null();
                    peak_builder.append_null();
                }
            }
        }
        match row.health {
            Some(health) => {
                if self.health_counters.is_none() {
                    let mut counters: [Int64Builder; 8] = Default::default();
                    let mut discarded = Float64Builder::new();
                    for _ in 0..self.rows {
                        for builder in &mut counters {
                            builder.append_null();
                        }
                        discarded.append_null();
                    }
                    self.health_counters = Some(counters);
                    self.health_discarded = Some(discarded);
                }
                let counters = self
                    .health_counters
                    .as_mut()
                    .expect("health builders were created");
                for (builder, count) in counters.iter_mut().zip(health.counters) {
                    builder.append_value(i64::try_from(count).unwrap_or(i64::MAX));
                }
                self.health_discarded
                    .as_mut()
                    .expect("health builders were created")
                    .append_value(health.discarded_state_energy_wh);
            }
            None => {
                self.missing_health = true;
                if let (Some(counters), Some(discarded)) = (
                    self.health_counters.as_mut(),
                    self.health_discarded.as_mut(),
                ) {
                    for builder in counters {
                        builder.append_null();
                    }
                    discarded.append_null();
                }
            }
        }
        self.rows += 1;
    }

    /// Finishes the homes table. When `folded_periods_override` is `Some`,
    /// every `entered_fold` row reports that intersection count and every
    /// other row reports zero; `None` keeps each row's stored count.
    pub(crate) fn finish(mut self, folded_periods_override: Option<usize>) -> RecordBatch {
        let mut periods = Int64Builder::new();
        match folded_periods_override {
            Some(folded) => {
                let folded = i64::try_from(folded).unwrap_or(i64::MAX);
                for entered in &self.entered_fold {
                    periods.append_value(if *entered { folded } else { 0 });
                }
            }
            None => {
                for value in &self.periods_folded {
                    periods.append_value(*value);
                }
            }
        }
        let mut fields = vec![
            Field::new("bldg_id", DataType::Int64, false),
            Field::new("weight", DataType::Float64, false),
            Field::new("status", DataType::Utf8, false),
            Field::new("reason", DataType::Utf8, true),
            Field::new("steps", DataType::Int64, false),
            Field::new("periods_folded", DataType::Int64, false),
        ];
        let mut arrays: Vec<Arc<dyn Array>> = vec![
            Arc::new(self.bldg_ids.finish()),
            Arc::new(self.weights.finish()),
            Arc::new(self.statuses.finish()),
            Arc::new(self.reasons.finish()),
            Arc::new(self.steps.finish()),
            Arc::new(periods.finish()),
        ];
        if let (Some(mut total_energy), Some(mut peak_power)) =
            (self.total_energy.take(), self.peak_power.take())
        {
            fields.push(Field::new("total_energy_kwh", DataType::Float64, true));
            fields.push(Field::new("peak_power_kw", DataType::Float64, true));
            arrays.push(Arc::new(total_energy.finish()));
            arrays.push(Arc::new(peak_power.finish()));
        }
        if let (Some(mut counters), Some(mut discarded)) =
            (self.health_counters.take(), self.health_discarded.take())
        {
            for (name, builder) in [
                ("health_port_rollbacks", 0usize),
                ("health_rejected_control_signals", 1),
                ("health_clamped_actions", 2),
                ("health_curve_index_clamps", 3),
                ("health_fluid_payload_absences", 4),
                ("health_evicted_actors", 5),
                ("health_cross_tier_deadband_events", 6),
                ("health_ideal_capacity_unsolved_steps", 7),
            ] {
                fields.push(Field::new(name, DataType::Int64, true));
                arrays.push(Arc::new(counters[builder].finish()));
            }
            fields.push(Field::new(
                "health_discarded_state_energy_wh",
                DataType::Float64,
                true,
            ));
            arrays.push(Arc::new(discarded.finish()));
        }
        let schema = Arc::new(Schema::new(fields));
        RecordBatch::try_new(schema, arrays).expect("the homes table is well formed")
    }
}

/// The homes table as a batch: one row per home, in entry order, with the
/// run metrics' columns when any home requested them and the run health's
/// typed counter columns when any home carries a run.
pub(crate) fn homes_batch(homes: &[HomeResult]) -> RecordBatch {
    let mut builder = HomesRowBuilder::new();
    for home in homes {
        builder.push(HomesTableRow::from_home_result(home));
    }
    builder.finish(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, Float64Array, TimestampMillisecondArray};
    use hares_core::RunHealth;
    use hares_types::Unit;

    fn field(name: &str, unit: &str) -> Field {
        Field::new(name, DataType::Float64, true).with_metadata(
            [("unit".to_string(), unit.to_string())]
                .into_iter()
                .collect(),
        )
    }

    /// Two variables: a power column (weighted sum across homes) and a
    /// temperature column (weighted mean across homes), the declared
    /// fields the schema builders write.
    fn two_fields() -> Vec<Field> {
        vec![
            declared_field(&declared(
                "Total Electric Power (kW)",
                Unit::Kilowatt,
                hares_types::VariableKind::Power,
                Aggregation::Mean,
            )),
            declared_field(&declared(
                "Temperature - Indoor (C)",
                Unit::Celsius,
                hares_types::VariableKind::Temperature,
                Aggregation::Mean,
            )),
        ]
    }

    /// One period's row for the two variables.
    fn row(power: Option<f64>, temp: Option<f64>) -> Vec<Option<f64>> {
        vec![power, temp]
    }

    fn column(batch: &RecordBatch, index: usize) -> Vec<Option<f64>> {
        let values = batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a Float64 column");
        (0..values.len())
            .map(|row| (!values.is_null(row)).then(|| values.value(row)))
            .collect()
    }

    fn time_labels(batch: &RecordBatch) -> Vec<i64> {
        let values = batch
            .column(0)
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .expect("a Timestamp Time column");
        (0..values.len()).map(|row| values.value(row)).collect()
    }

    /// A homes list whose closure telemetry is fed: one failed home (no
    /// account), two warm-up-ran homes and one warm-up-disabled home. The
    /// residuals are hand-derived for the distribution's assertions.
    fn homes_with_closure() -> Vec<HomeResult> {
        let home = |bldg_id: i64, closure: Option<HomeClosureTelemetry>| HomeResult {
            bldg_id,
            weight: 1.0,
            status: if closure.is_none() {
                HomeStatus::Failed("no run".to_string())
            } else {
                HomeStatus::Ok
            },
            reason: None,
            steps: 1,
            periods_folded: 0,
            metrics: None,
            closure,
            health: None,
        };
        vec![
            home(1, None),
            home(
                2,
                Some(HomeClosureTelemetry {
                    residual_wh: 30.0,
                    gross_wh: 30_000.0,
                    warmup_days_run: Some(2),
                }),
            ),
            home(
                3,
                Some(HomeClosureTelemetry {
                    residual_wh: -10.0,
                    gross_wh: 10_000.0,
                    warmup_days_run: Some(5),
                }),
            ),
            home(
                4,
                Some(HomeClosureTelemetry {
                    residual_wh: 0.0,
                    gross_wh: 0.0,
                    warmup_days_run: None,
                }),
            ),
        ]
    }

    /// The homes table carries the run health's typed counter columns when
    /// any home carries a run: one column per `RunHealth` counter, the
    /// value the run recorded, null for a home with no run. A lake
    /// manifest's rollup reads the counters from these columns, never
    /// from the reason string.
    #[test]
    fn homes_table_carries_every_health_counter_as_typed_columns() {
        let degraded = RunHealth {
            port_rollbacks: 1,
            rejected_control_signals: 2,
            clamped_actions: 3,
            curve_index_clamps: 4,
            fluid_payload_absences: 5,
            evicted_actors: 6,
            cross_tier_deadband_events: 7,
            ideal_capacity_unsolved_steps: 8,
            discarded_state_energy_wh: 9.5,
            ..RunHealth::default()
        };
        let homes = vec![
            HomeResult {
                bldg_id: 1,
                weight: 1.0,
                status: HomeStatus::Degraded("counter: 1".to_string()),
                reason: Some("the degradation".to_string()),
                steps: 1,
                periods_folded: 0,
                metrics: None,
                closure: None,
                health: Some(degraded),
            },
            HomeResult {
                bldg_id: 2,
                weight: 1.0,
                status: HomeStatus::Failed("no run".to_string()),
                reason: Some("no run".to_string()),
                steps: 0,
                periods_folded: 0,
                metrics: None,
                closure: None,
                health: None,
            },
        ];
        let batch = homes_batch(&homes);
        let column = |name: &str| -> Option<i64> {
            batch
                .schema()
                .fields()
                .iter()
                .find(|f| f.name() == name)
                .map(|_field| {
                    let values = batch
                        .column(batch.schema().index_of(name).expect("the column exists"))
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .expect("a typed counter column")
                        .clone();
                    values.value(0)
                })
        };
        assert_eq!(column("health_port_rollbacks"), Some(1));
        assert_eq!(column("health_rejected_control_signals"), Some(2));
        assert_eq!(column("health_clamped_actions"), Some(3));
        assert_eq!(column("health_curve_index_clamps"), Some(4));
        assert_eq!(column("health_fluid_payload_absences"), Some(5));
        assert_eq!(column("health_evicted_actors"), Some(6));
        assert_eq!(column("health_cross_tier_deadband_events"), Some(7));
        assert_eq!(column("health_ideal_capacity_unsolved_steps"), Some(8));
        let discarded = batch
            .column(
                batch
                    .schema()
                    .index_of("health_discarded_state_energy_wh")
                    .expect("exists"),
            )
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("the typed Wh column")
            .value(0);
        assert_eq!(discarded, 9.5);
        // The no-run home's counters are null, not zero.
        for name in [
            "health_port_rollbacks",
            "health_ideal_capacity_unsolved_steps",
        ] {
            let values = batch
                .column(batch.schema().index_of(name).expect("exists"))
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("a typed counter column");
            assert!(values.is_null(1), "{name} is null for a home with no run");
        }
    }

    /// The fleet's closure telemetry folds the per-home residuals' mean and
    /// nearest-rank p99 in Wh and ppm of each home's own gross flux, and
    /// the warm-up days-run histogram with the disabled count. Hand-derived
    /// on the four-home fixture: residuals {30, -10, 0} Wh, mean 20/3 Wh;
    /// sorted ppm: home 2 is +1000 ppm (30/30000), home 3 is -1000 ppm
    /// (10/10000 x 1e6 = 1000 in magnitude, signed negative), home 4 is
    /// 0.0 (a ppm of nothing); p99 nearest-rank over 3 values is the
    /// ceil(2.97)=3rd smallest, the largest.
    #[test]
    fn fleet_closure_telemetry_folds_mean_p99_and_warmup_days() {
        let result = FleetResult {
            aggregate: RecordBatch::new_empty(Arc::new(Schema::empty())),
            covered_weight: RecordBatch::new_empty(Arc::new(Schema::empty())),
            homes: homes_with_closure(),
            coverage: Coverage::default(),
            n_succeeded: 3,
            peak_live_home_results: 1,
            memory_budget: None,
        };
        let telemetry = result
            .energy_closure_telemetry()
            .expect("one home reported an account");
        assert_eq!(telemetry.homes_reported, 3);
        assert!((telemetry.residual_wh_mean - 20.0 / 3.0).abs() < 1e-12);
        // p99 nearest-rank over 3 values: the 3rd smallest = +30 Wh.
        assert!((telemetry.residual_wh_p99 - 30.0).abs() < 1e-12);
        assert!((telemetry.residual_ppm_mean - 0.0).abs() < 1e-9);
        // The largest signed ppm is home 2's +1000.
        assert!((telemetry.residual_ppm_p99 - 1000.0).abs() < 1e-9);
        assert_eq!(telemetry.warmup_days_run, BTreeMap::from([(2, 1), (5, 1)]));
        assert_eq!(telemetry.warmup_disabled_homes, 1);
    }

    /// A fleet with no reported account carries no telemetry.
    #[test]
    fn fleet_closure_telemetry_is_none_without_any_account() {
        let mut homes = homes_with_closure();
        for home in &mut homes {
            home.closure = None;
        }
        let result = FleetResult {
            aggregate: RecordBatch::new_empty(Arc::new(Schema::empty())),
            covered_weight: RecordBatch::new_empty(Arc::new(Schema::empty())),
            homes,
            coverage: Coverage::default(),
            n_succeeded: 0,
            peak_live_home_results: 1,
            memory_budget: None,
        };
        assert!(result.energy_closure_telemetry().is_none());
    }

    fn default_fold() -> FleetFold {
        FleetFold::new(FoldRows::Instant(
            FixedOffset::east_opt(0).expect("a zero offset is representable"),
        ))
    }

    /// A declared variable with the given name, unit, kind and over-time
    /// rule, the dwelling-sourced shape every catalogue variable carries.
    fn declared(
        name: &str,
        unit: Unit,
        kind: hares_types::VariableKind,
        aggregation: Aggregation,
    ) -> hares_output::VariableDef {
        hares_output::VariableDef {
            name: std::borrow::Cow::Owned(name.to_string()),
            unit,
            kind,
            aggregation,
            sampling: hares_types::Sampling::InstantAtEnd,
            nullable: true,
            source: hares_output::VariableSource::Dwelling,
            description: std::borrow::Cow::Owned("the test's variable".to_string()),
        }
    }

    /// A declared variable's field, the shape the schema builders write:
    /// the unit, kind, aggregation and across-homes tags in the field
    /// metadata, the declared rules the fold reads.
    fn declared_field(def: &hares_output::VariableDef) -> Field {
        hares_output::catalogue::variable_field(def)
            .as_ref()
            .clone()
    }

    /// The cross-home fold follows the declared kinds: three homes with
    /// weights 1.0, 2.5 and 0.5 and one period, with one variable of each
    /// kind whose rule the unit-keyed tables got wrong: a ratio (unit
    /// `fraction`), a binary state (unit `bool`), an intensive quantity
    /// declared to average across homes (unit `V`) and a quantity
    /// declared `Sum` over time and across homes (unit `count`). Each
    /// cell is the declared combination of the homes' period values,
    /// added in entry order and compared on bits: the weighted mean for
    /// the ratio, the state and the voltage; the weighted sum for the
    /// count. The enum kind's Mode fold is the fold's own already and its
    /// tests carry it.
    #[test]
    fn fleet_fold_follows_declared_kinds() {
        let defs = [
            declared(
                "Water Heater Fraction (fraction)",
                Unit::Fraction,
                hares_types::VariableKind::Ratio,
                Aggregation::Mean,
            ),
            declared(
                "Defrost Active (bool)",
                Unit::Boolean,
                hares_types::VariableKind::State,
                Aggregation::Mean,
            ),
            declared(
                "Grid Voltage (V)",
                Unit::Volt,
                hares_types::VariableKind::Quantity {
                    across_homes: hares_types::AcrossHomes::Mean,
                },
                Aggregation::Mean,
            ),
            declared(
                "Signal Count (count)",
                Unit::Count,
                hares_types::VariableKind::Quantity {
                    across_homes: hares_types::AcrossHomes::Sum,
                },
                Aggregation::Sum,
            ),
        ];
        let fields: Vec<Field> = defs.iter().map(declared_field).collect();
        let key = 0_i64;
        let homes: [(f64, Vec<Option<f64>>); 3] = [
            (1.0, vec![Some(0.2), Some(1.0), Some(120.0), Some(10.0)]),
            (2.5, vec![Some(0.3), Some(0.0), Some(121.0), Some(20.0)]),
            (0.5, vec![Some(0.4), Some(1.0), Some(119.0), Some(30.0)]),
        ];

        let mut fold = default_fold();
        for (index, (weight, values)) in homes.iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, values.clone());
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, periods) = fold.finish();

        assert_eq!(periods, 1);
        // The declared combination, added in entry order: the weighted
        // mean divides once after the last home, the weighted sum never
        // divides.
        let mean = |values: [f64; 3]| {
            (values[0] * 1.0 + values[1] * 2.5 + values[2] * 0.5) / (1.0 + 2.5 + 0.5)
        };
        let sum = |values: [f64; 3]| values[0] * 1.0 + values[1] * 2.5 + values[2] * 0.5;

        let ratio = column(&aggregate, 1);
        assert_eq!(
            ratio[0].unwrap().to_bits(),
            mean([0.2, 0.3, 0.4]).to_bits(),
            "the ratio folds to the weighted mean, not the weighted sum"
        );
        let state = column(&aggregate, 2);
        assert_eq!(
            state[0].unwrap().to_bits(),
            mean([1.0, 0.0, 1.0]).to_bits(),
            "the state folds to the weighted mean, the duty fraction"
        );
        let voltage = column(&aggregate, 3);
        assert_eq!(
            voltage[0].unwrap().to_bits(),
            mean([120.0, 121.0, 119.0]).to_bits(),
            "the intensive quantity folds to the weighted mean"
        );
        let count = column(&aggregate, 4);
        assert_eq!(
            count[0].unwrap().to_bits(),
            sum([10.0, 20.0, 30.0]).to_bits(),
            "the quantity declared Sum folds to the weighted sum"
        );
        for slot in 1..=4 {
            assert_eq!(
                column(&covered_weight, slot)[0].unwrap().to_bits(),
                4.0_f64.to_bits(),
                "every home's weight is behind every declared cell"
            );
        }
    }

    /// A field without the declared-kind metadata is a contract
    /// violation, not a guess: the typed error names the field, at the
    /// rules function and at the fold that takes its rules from it. The
    /// parent commit's suffix parsing guessed the rules from the column
    /// name's parenthesised suffix here; the fallback is gone.
    #[test]
    fn an_untagged_field_is_a_typed_error_naming_the_field() {
        let untagged = field("Schedule (-)", "-");
        let err = field_fleet_rules(&untagged)
            .expect_err("an untagged field is a contract violation, not a guess");
        assert!(
            matches!(err, FleetError::UndeclaredKind { .. }),
            "the typed error, got: {err:?}"
        );
        assert!(
            err.to_string().contains("Schedule (-)"),
            "the error names the field: {err}"
        );

        let fields = vec![untagged];
        let mut fold = default_fold();
        let mut table = BTreeMap::new();
        table.insert(0_i64, vec![Some(1.0)]);
        let err = fold
            .fold_home(0, 1.0, &fields, &table)
            .expect_err("an untagged field is rejected at the fold");
        assert!(
            matches!(err, FleetError::UndeclaredKind { ref name } if name == "Schedule (-)"),
            "the fold's error names the field: {err:?}"
        );
    }

    /// Three homes, one bucket: the fold's cells accumulate `v * w` and
    /// `w` home by home in entry order, and the mean divides once after
    /// the last home. The hand-computed sums use the same order.
    #[test]
    fn fold_accumulates_cells_in_entry_order() {
        let fields = two_fields();
        let key = 1_700_000_000_i64;
        let homes: [(f64, Vec<Option<f64>>); 3] = [
            (1.0, row(Some(0.1), Some(20.0))),
            (2.5, row(Some(1.5), Some(21.0))),
            (0.5, row(Some(10.0), Some(0.5))),
        ];

        let mut fold = default_fold();
        for (index, (weight, values)) in homes.iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, values.clone());
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, periods) = fold.finish();

        assert_eq!(periods, 1);
        let power = column(&aggregate, 1);
        let temp = column(&aggregate, 2);
        let expected_power: f64 = 0.1 * 1.0 + 1.5 * 2.5 + 10.0 * 0.5;
        let expected_temp: f64 = (20.0 * 1.0 + 21.0 * 2.5 + 0.5 * 0.5) / (1.0 + 2.5 + 0.5);
        assert_eq!(power[0].unwrap().to_bits(), expected_power.to_bits());
        assert_eq!(temp[0].unwrap().to_bits(), expected_temp.to_bits());
        let weight = column(&covered_weight, 1);
        assert_eq!(weight[0].unwrap().to_bits(), 4.0_f64.to_bits());
        // The naive local label: the instant key's wall clock at the
        // fold's offset (+00:00 here), in milliseconds.
        assert_eq!(time_labels(&aggregate), vec![1_700_000_000_i64 * 1000]);
    }

    /// The chunk barrier must not disturb the accumulation: the tables
    /// folded from one collected set and the tables folded one at a time
    /// give the same aggregate bits. This is the ordered-merge
    /// differential the row's acceptance test runs at fleet scale; the
    /// unit-level form runs here.
    #[test]
    fn chunked_fold_matches_the_unbounded_fold_on_bits() {
        let fields = two_fields();
        // Values whose entry-order sums are order-sensitive: a fold that
        // broke the entry order cannot pass on bits.
        let powers = [
            0.1,
            1.0,
            1.5,
            2.0,
            10.0,
            0.3,
            7.0,
            1.0 / 3.0,
            5.0,
            0.7,
            2.5,
            3.0,
        ];
        let temps = [
            20.0,
            -5.5,
            21.0,
            1.0 / 7.0,
            0.5,
            19.0,
            4.25,
            30.0,
            18.5,
            2.0,
            22.5,
            17.0,
        ];
        let weights = [1.0, 2.5, 0.5, 3.0, 1.5, 0.25, 4.0, 0.1, 2.0, 1.0, 5.0, 0.75];
        let keys: [i64; 3] = [1_700_000_000, 1_700_000_900, 1_700_001_800];

        let mut tables: Vec<BTreeMap<i64, Vec<Option<f64>>>> = Vec::new();
        for (home, _) in weights.iter().enumerate() {
            let mut table = BTreeMap::new();
            for (period, &key) in keys.iter().enumerate() {
                // One home carries a null in the middle period, to
                // exercise the covered weight.
                let null_period = home == 4 && period == 1;
                let power = Some(powers[home] + period as f64);
                let temp = if null_period {
                    None
                } else {
                    Some(temps[home] + period as f64)
                };
                table.insert(key, row(power, temp));
            }
            tables.push(table);
        }

        // The unbounded reference: every table folded from one collected
        // set, in entry order.
        let mut unbounded = default_fold();
        for (index, table) in tables.iter().enumerate() {
            unbounded
                .fold_home(index, weights[index], &fields, table)
                .expect("valid weight");
        }
        let (unbounded_aggregate, unbounded_weight, unbounded_periods) = unbounded.finish();

        // The bounded fold: one home's table folded and dropped at a
        // time, chunks of one.
        let mut bounded = default_fold();
        for (index, table) in tables.iter().enumerate() {
            bounded
                .fold_home(index, weights[index], &fields, table)
                .expect("valid weight");
        }
        let (bounded_aggregate, bounded_weight, bounded_periods) = bounded.finish();

        assert_eq!(unbounded_periods, bounded_periods);
        assert_eq!(
            unbounded_aggregate.num_columns(),
            bounded_aggregate.num_columns()
        );
        for slot in 0..unbounded_aggregate.num_columns() {
            let left = unbounded_aggregate.column(slot).to_data();
            let right = bounded_aggregate.column(slot).to_data();
            assert_eq!(
                left, right,
                "column {slot} differs between the unbounded and the bounded fold"
            );
        }
        for slot in 0..unbounded_weight.num_columns() {
            let left = unbounded_weight.column(slot).to_data();
            let right = bounded_weight.column(slot).to_data();
            assert_eq!(left, right, "covered weight column {slot} differs");
        }
    }

    /// A null value contributes to neither the cell's weighted sum nor
    /// its weight; a cell whose covered weight is zero is null.
    #[test]
    fn null_values_exclude_weight_and_a_zero_weight_cell_is_null() {
        let fields = two_fields();
        let key = 0_i64;

        let mut home_a = BTreeMap::new();
        home_a.insert(key, row(Some(4.0), Some(20.0)));
        let mut home_b = BTreeMap::new();
        home_b.insert(key, row(None, Some(30.0)));

        let mut fold = default_fold();
        fold.fold_home(0, 1.0, &fields, &home_a)
            .expect("valid weight");
        fold.fold_home(1, 2.0, &fields, &home_b)
            .expect("valid weight");
        let (aggregate, covered_weight, _) = fold.finish();

        // The power cell: home b's null contributes nothing, so the cell
        // is home a's value with covered weight 1.
        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            4.0_f64.to_bits()
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            1.0_f64.to_bits()
        );
        // The temperature cell: both homes contributed, weight 3.
        let expected: f64 = (20.0 * 1.0 + 30.0 * 2.0) / 3.0;
        assert_eq!(
            column(&aggregate, 2)[0].unwrap().to_bits(),
            expected.to_bits()
        );
        assert_eq!(
            column(&covered_weight, 2)[0].unwrap().to_bits(),
            3.0_f64.to_bits()
        );

        // A cell whose covered weight is zero is null: the only home
        // that reaches the variable carries a null there.
        let mut home_c = BTreeMap::new();
        home_c.insert(key, row(None, None));
        let mut fold = default_fold();
        fold.fold_home(0, 3.0, &fields, &home_c)
            .expect("valid weight");
        let (aggregate, covered_weight, _) = fold.finish();
        assert!(
            column(&aggregate, 1)[0].is_none(),
            "zero covered weight is null"
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            0.0_f64.to_bits()
        );
    }

    /// Homes with different column sets aggregate to the union, in order
    /// of first appearance in entry order; a mismatch no longer empties
    /// the aggregate. A variable only one home declares carries that
    /// home's value with its weight alone; a shared variable combines
    /// both homes by the rule in force.
    #[test]
    fn heterogeneous_columns_aggregate_to_the_union() {
        let key = 0_i64;
        let mut home_a = BTreeMap::new();
        home_a.insert(key, row(Some(1.0), Some(20.0)));
        let different = vec![
            declared_field(&declared(
                "Other Power (kW)",
                Unit::Kilowatt,
                hares_types::VariableKind::Power,
                Aggregation::Mean,
            )),
            declared_field(&declared(
                "Temperature - Indoor (C)",
                Unit::Celsius,
                hares_types::VariableKind::Temperature,
                Aggregation::Mean,
            )),
        ];
        let mut home_b = BTreeMap::new();
        home_b.insert(key, row(Some(2.0), Some(21.0)));

        let mut fold = default_fold();
        fold.fold_home(0, 1.0, &two_fields(), &home_a)
            .expect("valid weight");
        fold.fold_home(1, 1.0, &different, &home_b)
            .expect("valid weight");
        let (aggregate, covered_weight, periods) = fold.finish();

        assert_eq!(periods, 1);
        let names: Vec<&str> = aggregate
            .schema_ref()
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Time",
                "Total Electric Power (kW)",
                "Temperature - Indoor (C)",
                "Other Power (kW)",
            ],
            "the union in order of first appearance"
        );
        // The power column: home a's alone (home b declares the other
        // power column), covered weight 1.
        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            1.0_f64.to_bits()
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            1.0_f64.to_bits()
        );
        // The shared temperature column means across homes.
        assert_eq!(
            column(&aggregate, 2)[0].unwrap().to_bits(),
            20.5_f64.to_bits()
        );
        assert_eq!(
            column(&covered_weight, 2)[0].unwrap().to_bits(),
            2.0_f64.to_bits()
        );
        // The other power column: home b's alone, covered weight 1.
        assert_eq!(
            column(&aggregate, 3)[0].unwrap().to_bits(),
            2.0_f64.to_bits()
        );
        assert_eq!(
            column(&covered_weight, 3)[0].unwrap().to_bits(),
            1.0_f64.to_bits()
        );
        assert_eq!(covered_weight.num_rows(), 1);
    }

    /// A nonempty fold with an empty intersection keeps the full schema
    /// at zero rows.
    #[test]
    fn empty_intersection_keeps_the_schema() {
        let fields = two_fields();
        let mut home_a = BTreeMap::new();
        home_a.insert(0_i64, row(Some(1.0), Some(20.0)));
        let mut home_b = BTreeMap::new();
        home_b.insert(900_i64, row(Some(2.0), Some(21.0)));

        let mut fold = default_fold();
        fold.fold_home(0, 1.0, &fields, &home_a)
            .expect("valid weight");
        fold.fold_home(1, 1.0, &fields, &home_b)
            .expect("valid weight");
        let (aggregate, covered_weight, periods) = fold.finish();

        assert_eq!(periods, 0);
        assert_eq!(aggregate.num_columns(), 3, "Time plus the two variables");
        assert_eq!(aggregate.num_rows(), 0);
        assert_eq!(covered_weight.num_rows(), 0);
    }

    /// An invalid weight among the folding homes is the aggregate's
    /// defense-in-depth error, named with the home's entry index.
    #[test]
    fn invalid_weight_is_named_by_entry_index() {
        let fields = two_fields();
        let mut home = BTreeMap::new();
        home.insert(0_i64, row(Some(1.0), Some(20.0)));

        let mut fold = default_fold();
        let err = fold
            .fold_home(7, f64::NAN, &fields, &home)
            .expect_err("a NaN weight is rejected");
        assert!(
            matches!(err, FleetError::InvalidAggregationWeight { index: 7, .. }),
            "got: {err:?}"
        );
    }

    /// An Enum-kind column's field: the unit and the label count in the
    /// field's metadata, the shape the schema builders write. The mode
    /// columns' unit is the dimensionless `-`, so no unit string
    /// identifies an Enum column: the label count does.
    fn enum_field(name: &str, labels: usize) -> Field {
        Field::new(name, DataType::Float64, true).with_metadata(
            [
                ("unit".to_string(), "-".to_string()),
                ("enum_labels".to_string(), labels.to_string()),
            ]
            .into_iter()
            .collect(),
        )
    }

    /// An Enum column's field resolves to the Mode rule with the
    /// metadata's label count over time, whatever its unit string; the
    /// across-homes fold reads the label count, not the across rule.
    #[test]
    fn enum_field_rules_are_mode_with_the_label_count() {
        let (over_time, across) = field_fleet_rules(&enum_field("Mode (-)", 7))
            .expect("the label count is the Enum column's tag");
        assert!(
            matches!(over_time.aggregation, Aggregation::Mode),
            "an Enum column folds by Mode over time"
        );
        assert_eq!(
            over_time.enum_codes,
            Some(7),
            "the label count feeds the rule"
        );
        assert!(
            matches!(across, hares_types::AcrossHomes::Mean),
            "the across rule of an Enum column is inert: the fold reads the label count"
        );
    }

    /// The fleet's Enum column folds to the code with the greatest summed
    /// weight: homes with weights 1, 1 and 3 reporting modes 0, 0 and 2
    /// in one period fold to 2, the weighted Mode, never the weighted
    /// mean (1.2, which is no code).
    #[test]
    fn fleet_mode_uses_summed_weight() {
        let fields = vec![enum_field("Mode (-)", 3)];
        let key = 0_i64;
        let homes: [(f64, Option<f64>); 3] = [(1.0, Some(0.0)), (1.0, Some(0.0)), (3.0, Some(2.0))];

        let mut fold = default_fold();
        for (index, (weight, code)) in homes.iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, vec![*code]);
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, _) = fold.finish();

        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            2.0_f64.to_bits(),
            "the weighted Mode, not the weighted mean 1.2"
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            5.0_f64.to_bits(),
            "every home's weight voted"
        );
    }

    /// Two homes whose modes disagree: the fold is the weighted Mode with
    /// the tie to the lowest code, never the mean of the codes. Weights 1
    /// and 1 reporting codes 2 and 1 tie on summed weight, so the lowest
    /// code wins; their mean, 1.5, is no code at all.
    #[test]
    fn fleet_mode_ties_break_to_the_lowest_code() {
        let fields = vec![enum_field("Mode (-)", 3)];
        let key = 0_i64;

        let mut fold = default_fold();
        for (index, (weight, code)) in [(1.0, 2.0), (1.0, 1.0)].iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, vec![Some(*code)]);
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, _) = fold.finish();

        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            1.0_f64.to_bits(),
            "the tie breaks to the lowest code, not the mean 1.5"
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            2.0_f64.to_bits()
        );
    }

    /// A home whose mode cell is null does not vote; a cell every home
    /// left null is null.
    #[test]
    fn fleet_mode_ignores_null_homes() {
        let fields = vec![enum_field("Mode (-)", 3)];
        let key = 0_i64;

        let mut fold = default_fold();
        for (index, (weight, code)) in [(2.0, None), (1.0, Some(2.0))].iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, vec![*code]);
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, _) = fold.finish();
        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            2.0_f64.to_bits(),
            "the null home does not vote"
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            1.0_f64.to_bits(),
            "only the voting home's weight"
        );

        let mut fold = default_fold();
        for index in 0..2 {
            let mut table = BTreeMap::new();
            table.insert(key, vec![None]);
            fold.fold_home(index, 1.0, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, _) = fold.finish();
        assert!(column(&aggregate, 1)[0].is_none(), "no vote is null");
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            0.0_f64.to_bits()
        );
    }

    /// Heterogeneous stage-count fleets fold legal 5+ stage codes
    /// regardless of home order: a later home's wider label table widens
    /// the column and its existing vote buckets, and an earlier wider
    /// table keeps later narrower homes' codes legal.
    #[test]
    fn fleet_mode_widens_enum_labels_across_heterogeneous_homes() {
        let key = 0_i64;
        let cases: [(bool, f64, f64, f64, f64, f64); 4] = [
            (false, 1.0, 2.0, 6.0, 3.0, 6.0),
            (true, 1.0, 2.0, 6.0, 3.0, 6.0),
            (true, 1.0, 2.0, 7.0, 4.0, 7.0),
            (false, 2.0, 1.0, 6.0, 3.0, 3.0),
        ];
        for (wide_first, narrow_weight, wide_weight, wide_code, narrow_code, expected) in cases {
            let wide = vec![enum_field("Speed (-)", 8)];
            let narrow = vec![enum_field("Speed (-)", 5)];
            let mut fold = default_fold();
            let homes: [(Vec<Field>, f64, f64); 2] = if wide_first {
                [
                    (wide, wide_weight, wide_code),
                    (narrow, narrow_weight, narrow_code),
                ]
            } else {
                [
                    (narrow, narrow_weight, narrow_code),
                    (wide, wide_weight, wide_code),
                ]
            };
            for (index, (fields, weight, code)) in homes.iter().enumerate() {
                let mut table = BTreeMap::new();
                table.insert(key, vec![Some(*code)]);
                fold.fold_home(index, *weight, fields, &table)
                    .expect("valid weight");
            }
            let (aggregate, _, _) = fold.finish();
            assert_eq!(
                column(&aggregate, 1)[0].unwrap().to_bits(),
                expected.to_bits(),
                "wide_first={wide_first}, narrow_weight={narrow_weight}, wide_weight={wide_weight}: the weighted stage vote must survive widening"
            );
            assert_eq!(
                aggregate
                    .schema()
                    .field(1)
                    .metadata()
                    .get("enum_labels")
                    .map(String::as_str),
                Some("8"),
                "the widened label count reaches the output field metadata"
            );
        }
    }

    /// The pre-mutation fold-growth projection includes mid-fold enum label
    /// widening of existing buckets' count vectors and the final Arrow table
    /// projection covers the tables `finish` actually builds.
    #[test]
    fn projected_fold_growth_accounts_for_mid_fold_enum_widening() {
        let mut fold = default_fold();
        let narrow = vec![enum_field("Speed (-)", 2)];
        let wide = vec![enum_field("Speed (-)", 8)];
        let mut first = BTreeMap::new();
        first.insert(0_i64, vec![Some(0.0)]);
        first.insert(60_i64, vec![Some(1.0)]);
        let growth_first = fold
            .projected_growth_bytes(0, 1.0, &narrow, &first)
            .expect("valid first home");
        assert!(
            growth_first > 0,
            "the first fold allocates cells and columns"
        );
        fold.fold_home(0, 1.0, &narrow, &first)
            .expect("the first fold succeeds");

        let mut second = BTreeMap::new();
        second.insert(0_i64, vec![Some(3.0)]);
        let growth_widen = fold
            .projected_growth_bytes(1, 1.0, &wide, &second)
            .expect("valid widening home");
        // The first narrow fold allocated each bucket's count vector with
        // four-code capacity; widening to eight codes grows every existing
        // bucket's vector by four f64 slots.
        assert!(
            growth_widen >= 2 * 4 * std::mem::size_of::<f64>() as u64,
            "the widening projection must cover every existing bucket's count vector: {growth_widen}"
        );
        fold.fold_home(1, 1.0, &wide, &second)
            .expect("the widening fold succeeds");
        let projected_finish = fold.projected_finish_tables_bytes();
        let (aggregate, covered_weight, _) = fold.finish();
        let actual =
            (aggregate.get_array_memory_size() + covered_weight.get_array_memory_size()) as u64;
        assert!(
            projected_finish >= actual,
            "the pre-finish projection must cover the actual Arrow tables: projected={projected_finish}, actual={actual}"
        );
    }

    #[test]
    fn fleet_fold_resizes_untouched_buckets_when_columns_grow() {
        let kind = || hares_types::VariableKind::Power;
        let first = vec![declared_field(&declared(
            "A",
            Unit::Kilowatt,
            kind(),
            Aggregation::Mean,
        ))];
        let second = vec![
            declared_field(&declared("A", Unit::Kilowatt, kind(), Aggregation::Mean)),
            declared_field(&declared("B", Unit::Kilowatt, kind(), Aggregation::Mean)),
        ];
        let mut fold = default_fold();
        let mut home_a = BTreeMap::new();
        home_a.insert(0_i64, vec![Some(1.0)]);
        fold.fold_home(0, 1.0, &first, &home_a)
            .expect("home A establishes the first column and bucket");
        let mut home_b = BTreeMap::new();
        home_b.insert(60_i64, vec![Some(2.0), Some(20.0)]);
        let projected = fold
            .projected_growth_bytes(1, 1.0, &second, &home_b)
            .expect("projection covers the column growth");
        fold.fold_home(1, 1.0, &second, &home_b)
            .expect("home B grows columns while visiting only its own bucket");
        let mut home_c = BTreeMap::new();
        home_c.insert(0_i64, vec![Some(3.0), Some(30.0)]);
        let growth_c = fold
            .projected_growth_bytes(2, 1.0, &second, &home_c)
            .expect("projection covers old bucket cell growth");
        let old_bucket_growth = grown_buffer_capacity_bytes::<Cell>(1, 2);
        assert!(
            projected >= old_bucket_growth,
            "projection must count the untouched bucket's cell growth: {projected}"
        );
        assert_eq!(
            growth_c, 0,
            "home C revisits an already-resized bucket with no new column growth"
        );
        fold.fold_home(2, 1.0, &second, &home_c)
            .expect("home C revisits the older bucket with no new column");
        let cells = fold.cells.get(&0_i64).expect("old bucket exists");
        assert_eq!(cells.len(), 2, "the old bucket holds both columns");
        assert_eq!(cells[0].sum_vw.to_bits(), 4.0_f64.to_bits());
        assert_eq!(cells[0].weight.to_bits(), 2.0_f64.to_bits());
        assert_eq!(cells[1].sum_vw.to_bits(), 30.0_f64.to_bits());
        assert_eq!(cells[1].weight.to_bits(), 1.0_f64.to_bits());
        let _ = fold.finish();
    }

    #[test]
    fn empty_finish_projection_covers_schema_preserving_tables() {
        let mut fold = default_fold();
        let mut table = BTreeMap::new();
        table.insert(0_i64, row(Some(1.0), Some(20.0)));
        fold.fold_home(0, 0.0, &two_fields(), &table)
            .expect("a zero-weight home still establishes the fragment schema");

        let projected = fold.projected_empty_finish_tables_bytes();
        let (aggregate, covered_weight) = fold.finish_empty_schema();
        let actual =
            (aggregate.get_array_memory_size() + covered_weight.get_array_memory_size()) as u64;

        assert_eq!(aggregate.num_rows(), 0);
        assert_eq!(covered_weight.num_rows(), 0);
        assert_eq!(aggregate.num_columns(), 3);
        assert!(
            projected >= actual,
            "the pre-finish projection must cover the empty Arrow tables: \
             projected={projected}, actual={actual}"
        );
    }

    /// A binary State column keeps the weighted mean, which is the duty
    /// fraction: homes with weights 1 and 3 reporting states 1 and 0 fold
    /// to 0.25. The Mode fold never touches a State column.
    #[test]
    fn fleet_binary_state_is_weighted_duty_fraction() {
        let fields = vec![declared_field(&declared(
            "Defrost State (-)",
            Unit::Boolean,
            hares_types::VariableKind::State,
            Aggregation::Mean,
        ))];
        let key = 0_i64;

        let mut fold = default_fold();
        for (index, (weight, state)) in [(1.0, 1.0), (3.0, 0.0)].iter().enumerate() {
            let mut table = BTreeMap::new();
            table.insert(key, vec![Some(*state)]);
            fold.fold_home(index, *weight, &fields, &table)
                .expect("valid weight");
        }
        let (aggregate, covered_weight, _) = fold.finish();

        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            0.25_f64.to_bits(),
            "the duty fraction"
        );
        assert_eq!(
            column(&covered_weight, 1)[0].unwrap().to_bits(),
            4.0_f64.to_bits()
        );
    }

    /// A home with no reduced rows folds no value: the fold's homes count
    /// and the intersection exclude it, and its status stands on its own.
    #[test]
    fn a_home_without_rows_folds_nothing() {
        let fields = two_fields();
        let mut home_a = BTreeMap::new();
        home_a.insert(0_i64, row(Some(1.0), Some(20.0)));
        let empty: BTreeMap<i64, Vec<Option<f64>>> = BTreeMap::new();

        let mut fold = default_fold();
        fold.fold_home(0, 1.0, &fields, &empty)
            .expect("valid weight");
        fold.fold_home(1, 2.0, &fields, &home_a)
            .expect("valid weight");
        let folded = fold.folded;
        let (aggregate, _, periods) = fold.finish();

        assert_eq!(folded, 1, "only the home with rows folded");
        assert_eq!(periods, 1);
        assert_eq!(
            column(&aggregate, 1)[0].unwrap().to_bits(),
            2.0_f64.to_bits()
        );
    }
}
