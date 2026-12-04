#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    hares_fuzz::parse_schedule_csv(data);
    hares_fuzz::parse_resstock_csv(data);
});
