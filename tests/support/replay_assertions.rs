//! Bitwise frame and metric comparisons shared by the replay integration
//! suites.
//!
//! A replay must reproduce a run's frames exactly, so the comparison is on
//! bits, not on the float `PartialEq`: `-0.0` and `0.0` are equal under
//! `PartialEq` but carry different bits, while NaN payloads need a bit-level
//! comparison rather than `PartialEq`. Float64 columns compare by bit
//! pattern, every other column by value.

use arrow::array::Array;
use arrow::record_batch::RecordBatch;
use hares_core::RunResult;

/// The run's report batches, flattened across reports in report order.
pub fn memory_batches(result: &RunResult) -> Vec<RecordBatch> {
    result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect()
}

/// Every column of every batch compared bitwise: float64 columns by their
/// bit patterns, every other column by its bytes.
pub fn assert_batches_bitwise_equal(a: &[RecordBatch], b: &[RecordBatch], context: &str) {
    assert_eq!(a.len(), b.len(), "{context}: the same batch count");
    for (index, (left, right)) in a.iter().zip(b.iter()).enumerate() {
        assert_eq!(
            left.schema().fields(),
            right.schema().fields(),
            "{context}: batch {index} schemas"
        );
        for (column, (l, r)) in left.columns().iter().zip(right.columns()).enumerate() {
            let name = left.schema().field(column).name().to_string();
            match (
                l.as_any().downcast_ref::<arrow::array::Float64Array>(),
                r.as_any().downcast_ref::<arrow::array::Float64Array>(),
            ) {
                (Some(l), Some(r)) => {
                    assert_eq!(l.len(), r.len(), "{context}: {name} length");
                    for row in 0..l.len() {
                        let lv = if l.is_null(row) {
                            None
                        } else {
                            Some(l.value(row).to_bits())
                        };
                        let rv = if r.is_null(row) {
                            None
                        } else {
                            Some(r.value(row).to_bits())
                        };
                        assert_eq!(lv, rv, "{context}: {name} row {row}");
                    }
                }
                _ => {
                    assert_eq!(l, r, "{context}: {name} values");
                }
            }
        }
    }
}

/// Two metric sets compared on their deterministic serialized bytes, which
/// preserve every float's bit pattern.
pub fn assert_metrics_bitwise_equal(
    original: &Option<hares_core::RunMetrics>,
    replayed: &Option<hares_core::RunMetrics>,
    context: &str,
) {
    let original_bytes = postcard::to_allocvec(original).expect("the original metrics serialize");
    let replayed_bytes = postcard::to_allocvec(replayed).expect("the replayed metrics serialize");
    assert_eq!(original_bytes, replayed_bytes, "{context}");
}

/// Two runs' reports and metrics compared on bits.
pub fn assert_runs_bitwise_equal(original: &RunResult, replayed: &RunResult, context: &str) {
    assert_batches_bitwise_equal(
        &memory_batches(original),
        &memory_batches(replayed),
        &format!("{context}: the reports on bits"),
    );
    assert_metrics_bitwise_equal(
        &original.metrics,
        &replayed.metrics,
        &format!("{context}: the metrics on bits"),
    );
}
