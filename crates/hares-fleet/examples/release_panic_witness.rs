//! The release profile's panic strategy, witnessed as a runnable binary.
//!
//! `[profile.release]` must keep `panic = "unwind"`: PyO3 turns a Rust panic
//! into a Python exception by unwinding, and `hares_fleet::fleet::run_home`
//! contains a dwelling's panic with `catch_unwind` so one dwelling's failure
//! cannot take the fleet process down. Cargo ignores the profile's panic
//! strategy for test-harness targets, so a `cargo test` arm cannot witness it;
//! this example is built as a normal release binary and can.
//!
//! Run `cargo run --release --locked -p hares-fleet --example release_panic_witness`:
//! exit 0 means the panic unwound and was caught, while a `panic = "abort"`
//! profile aborts the process before the catch (exit 134) and fails the gate.

use std::panic;

fn main() {
    let caught = panic::catch_unwind(|| panic!("release panic witness"));
    assert!(
        caught.is_err(),
        "the release profile must unwind so catch_unwind can contain a panic"
    );
}
