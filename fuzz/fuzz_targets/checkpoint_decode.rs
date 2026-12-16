#![no_main]

use arbitrary::Arbitrary;
use hares_fuzz::checkpoint::{self, CheckpointFrame};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut input = arbitrary::Unstructured::new(data);
    if let Ok(frame) = CheckpointFrame::arbitrary(&mut input) {
        let _ = checkpoint::decode(frame, input.take_rest());
    }
});
