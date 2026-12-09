//! The streaming recorder's allocation witnesses: consecutive chunks reuse
//! their pre-sized buffers instead of geometrically re-growing, and an
//! all-valid chunk materializes no null bitmap. This is a separate test
//! binary because `#[global_allocator]` applies to the whole binary: the
//! counts must come from the counting allocator, not from an uninstrumented
//! process.

use arrow::array::Array;
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use hares_input::Destination;
use hares_output::StreamingRecorder;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn test_schema() -> Schema {
    Schema::new(vec![
        Field::new(
            "Time",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        ),
        Field::new("Electric Power (kW)", DataType::Float64, true),
        Field::new("Gas Power (therms/hour)", DataType::Float64, true),
    ])
}

fn memory_recorder(chunk_size: usize) -> StreamingRecorder {
    StreamingRecorder::new(test_schema(), chunk_size, Destination::Memory).expect("recorder")
}

/// The allocations the calling thread makes while `run` executes.
fn allocations_during(run: impl FnOnce()) -> u64 {
    let before = thread_allocations().expect("the test installs the counting allocator");
    run();
    let after = thread_allocations().expect("the test installs the counting allocator");
    after - before
}

/// The three recorder hand-offs a step's row can arrive through.
#[derive(Clone, Copy, Debug)]
enum PushKind {
    Slice,
    AllValid,
    Bits,
}

impl PushKind {
    fn push(self, recorder: &mut StreamingRecorder, timestamp: i64, value: f64) {
        let values = [value, value * 2.0];
        match self {
            PushKind::Slice => recorder.push_row(timestamp, &values, &[true, true]),
            PushKind::AllValid => recorder.push_row_all_valid(timestamp, &values),
            PushKind::Bits => recorder.push_row_bits(timestamp, &values, &[0b11]),
        }
        .expect("push row");
    }
}

/// After a flush pre-sizes the replacement buffers, a full chunk of
/// all-valid pushes allocates nothing: the buffers are reused, not
/// geometrically re-grown. A doubling `Vec` would allocate on the way to
/// the next chunk, so a zero count here is the witness.
#[test]
fn all_valid_push_loops_allocate_nothing_between_flushes() {
    for push in [PushKind::Slice, PushKind::AllValid, PushKind::Bits] {
        let mut recorder = memory_recorder(8);
        // Fill and flush the first chunk unmeasured: the flush allocates
        // the batch and the pre-sized replacements.
        for i in 0..8_i64 {
            push.push(&mut recorder, i, i as f64);
        }

        // Three steady-state chunks: each measured push loop runs with the
        // buffers a preceding flush pre-sized, so it allocates nothing.
        for chunk in 0..3_i64 {
            let base = 8 * (chunk + 1);
            let allocated = allocations_during(|| {
                for i in 0..7_i64 {
                    push.push(&mut recorder, base + i, (base + i) as f64);
                }
            });
            assert_eq!(
                allocated, 0,
                "{push:?}: the steady-state push loop must reuse the pre-sized buffers"
            );
            // The eighth row flushes (unmeasured); its replacements are
            // pre-sized for the next measured chunk.
            push.push(&mut recorder, base + 7, (base + 7) as f64);
        }
        recorder.flush_and_close().expect("close");
    }
}

/// An all-valid chunk emits no validity bitmap: the common case costs no
/// null-buffer bytes, and the pushes that filled it allocated none.
#[test]
fn all_valid_chunks_allocate_no_null_bitmap() {
    let mut recorder = memory_recorder(4);
    // Three pushes stay below the chunk boundary, so the measured region
    // is the steady-state push loop, not a flush.
    let allocated = allocations_during(|| {
        for i in 0..3_i64 {
            recorder
                .push_row_all_valid(i, &[i as f64, 0.0])
                .expect("push");
        }
    });
    assert_eq!(allocated, 0, "an all-valid chunk's pushes allocate nothing");
    recorder.push_row_all_valid(3, &[3.0, 0.0]).expect("push");
    recorder.flush_and_close().expect("close");

    for batch in recorder.flushed_batches() {
        for column in 1..batch.num_columns() {
            assert!(
                batch.column(column).nulls().is_none(),
                "an all-valid column carries no null bitmap"
            );
        }
    }
}

/// A chunk's first null materializes only the nulled column's bitmap; the
/// all-valid columns stay bitmap-free.
#[test]
fn nullable_chunk_materializes_only_the_nulled_column() {
    let mut recorder = memory_recorder(4);
    recorder
        .push_row(0, &[1.0, 2.0], &[true, false])
        .expect("push");
    recorder
        .push_row(1, &[3.0, 4.0], &[true, true])
        .expect("push");
    recorder.flush_and_close().expect("close");

    let batch = &recorder.flushed_batches()[0];
    assert!(
        batch.column(1).nulls().is_none(),
        "the all-valid column stays bitmap-free"
    );
    assert!(
        batch.column(2).nulls().is_some(),
        "the nulled column materializes a bitmap"
    );
}
