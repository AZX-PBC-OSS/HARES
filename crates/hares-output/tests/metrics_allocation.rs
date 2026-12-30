//! The metrics accumulator's steady-state allocation witness: once the
//! calculator's dense end-use slots and rolling peak ring are built,
//! `accumulate_row_with_validity` reads a producer row and its packed
//! validity and folds them with no heap allocation. This is a separate test
//! binary because `#[global_allocator]` applies to the whole binary: the
//! counts must come from the counting allocator, not from an uninstrumented
//! process.

use chrono::Duration;
use hares_input::SimulationConfig;
use hares_output::columns::{
    RUNTIME_COOLING_SETPOINT_COL, RUNTIME_HEATING_SETPOINT_COL, SCHEDULED_COOLING_SETPOINT_COL,
    SCHEDULED_HEATING_SETPOINT_COL,
};
use hares_output::metrics::{MetricsCalculator, MetricsInputPlan};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[path = "../../../tests/support/fixture_start.rs"]
mod fixture_start;

fn test_config() -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: fixture_start::fixture_start(),
        duration: Duration::hours(1),
        time_res: Duration::hours(1),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 16,
        master_seed: 0,
        setpoint_deadband_c: Some(2.0),
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::default(),
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The producer surface the measured calculator reads: two end-use columns
/// fold into `hvac_heating`, a third is `battery`, active HVAC delivery feeds
/// both active-step counters, and the real emitted setpoint chain is present
/// so the row walks the comfort and unmet-hour branches too.
fn surface() -> Vec<String> {
    [
        "Total Electric Power (kW)",
        "Grid Electric Power (kW)",
        "HVAC Heating End Use Electric Power (kW)",
        "Battery End Use Electric Power (kW)",
        "HVAC Heating End Use Electric Power (kW)",
        "Temperature - Indoor (C)",
        SCHEDULED_HEATING_SETPOINT_COL,
        RUNTIME_HEATING_SETPOINT_COL,
        SCHEDULED_COOLING_SETPOINT_COL,
        RUNTIME_COOLING_SETPOINT_COL,
        "Window Transmitted Solar Gain (W)",
        "HVAC Cooling End Use Electric Power (kW)",
        "HVAC Heating Delivered (W)",
        "HVAC Cooling Delivered (W)",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect()
}

/// One row on that surface: the zone sits above the active cooling bound,
/// the runtime heating cell is unwritten (falling back to the scheduled
/// tier), and a window gain is present.
fn row() -> Vec<f64> {
    vec![
        5.0,    // Total Electric Power (kW)
        4.0,    // Grid Electric Power (kW)
        1.0,    // HVAC Heating End Use Electric Power (kW)
        2.0,    // Battery End Use Electric Power (kW)
        0.5,    // HVAC Heating End Use Electric Power (kW) (folded)
        30.0,   // Temperature - Indoor (C), above the cooling bound
        20.0,   // Scheduled Heating Setpoint (C)
        0.0,    // Runtime Heating Setpoint (C), unwritten (null)
        24.0,   // Scheduled Cooling Setpoint (C)
        26.0,   // Runtime Cooling Setpoint (C), valid, wins
        100.0,  // Window Transmitted Solar Gain (W)
        0.5,    // HVAC Cooling End Use Electric Power (kW)
        1000.0, // HVAC Heating Delivered (W), active
        2000.0, // HVAC Cooling Delivered (W), active
    ]
}

/// The row's validity: every slot written except the runtime heating
/// setpoint, whose clear bit reads as null.
fn validity_words() -> Vec<u64> {
    let mut words = vec![0u64; row().len().div_ceil(u64::BITS as usize)];
    for slot in 0..row().len() {
        if slot != 7 {
            words[slot / u64::BITS as usize] |= 1 << (slot % u64::BITS as usize);
        }
    }
    words
}

/// The allocations the calling thread makes while `run` executes.
fn allocations_during(run: impl FnOnce()) -> u64 {
    let before = thread_allocations().expect("the test installs the counting allocator");
    run();
    let after = thread_allocations().expect("the test installs the counting allocator");
    after - before
}

/// After one warm-up row, a steady-state loop of row folds allocates
/// nothing: the dense end-use slots and the rolling peak ring are
/// pre-sized at construction, and the validity words are the caller's
/// pre-allocated buffer, so the hot path only reads and adds.
#[test]
fn accumulate_row_allocates_nothing_in_steady_state() {
    let config = test_config();
    let plan = MetricsInputPlan::build(&surface(), &config, &[]).expect("metrics plan builds");
    let mut calc = MetricsCalculator::new(plan, 900, &config).expect("calculator builds");

    let row = row();
    let validity = validity_words();
    calc.accumulate_row_with_validity(&row, &validity)
        .expect("warm-up row");

    let allocated = allocations_during(|| {
        for _ in 0..100 {
            calc.accumulate_row_with_validity(&row, &validity)
                .expect("row");
        }
    });
    assert_eq!(
        allocated, 0,
        "the steady-state row fold must reuse the pre-sized slots and ring"
    );
    let snapshot = calc.snapshot();
    assert_eq!(snapshot.accumulators.hvac_heating_active_steps, 101);
    assert_eq!(snapshot.accumulators.hvac_cooling_active_steps, 101);
}
