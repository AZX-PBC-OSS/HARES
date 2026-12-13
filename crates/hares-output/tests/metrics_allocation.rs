//! The metrics accumulator's steady-state allocation witness: once the
//! calculator's dense end-use slots and rolling peak ring are built,
//! `accumulate_row` reads a producer row and folds it with no heap
//! allocation. This is a separate test binary because `#[global_allocator]`
//! applies to the whole binary: the counts must come from the counting
//! allocator, not from an uninstrumented process.

use chrono::Duration;
use hares_input::SimulationConfig;
use hares_output::metrics::{MetricsCalculator, MetricsInputPlan};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[path = "../../../tests/support/fixture_start.rs"]
mod fixture_start;

fn test_config() -> SimulationConfig {
    SimulationConfig {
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
    }
}

/// The producer surface the measured calculator reads: two end-use columns
/// fold into `hvac_heating`, a third is `battery`, and the setpoint inputs
/// and an HVAC capacity pair are present so the row walks the comfort and
/// capacity branches too.
fn surface() -> Vec<String> {
    [
        "Total Electric Power (kW)",
        "Grid Electric Power (kW)",
        "HVAC Heating End Use Electric Power (kW)",
        "Battery End Use Electric Power (kW)",
        "HVAC Heating End Use Electric Power (kW)",
        "Temperature - Indoor (C)",
        "HVAC Heating Setpoint (C)",
        "HVAC Cooling Setpoint (C)",
        "HVAC Heating Delivered (W)",
        "hvac_heating_capacity_w",
        "Window Transmitted Solar Gain (W)",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect()
}

/// One row on that surface: the zone sits outside its deadband at HVAC
/// capacity, and a window gain is present.
fn row() -> Vec<f64> {
    vec![
        5.0,    // Total Electric Power (kW)
        4.0,    // Grid Electric Power (kW)
        1.0,    // HVAC Heating End Use Electric Power (kW)
        2.0,    // Battery End Use Electric Power (kW)
        0.5,    // HVAC Heating End Use Electric Power (kW) (folded)
        30.0,   // Temperature - Indoor (C), above the cooling bound
        20.0,   // HVAC Heating Setpoint (C)
        24.0,   // HVAC Cooling Setpoint (C)
        3000.0, // HVAC Heating Delivered (W)
        3000.0, // hvac_heating_capacity_w, delivered at capacity
        100.0,  // Window Transmitted Solar Gain (W)
    ]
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
/// pre-sized at construction, so the hot path only reads and adds.
#[test]
fn accumulate_row_allocates_nothing_in_steady_state() {
    let config = test_config();
    let plan = MetricsInputPlan::build(&surface(), &config, &[]).expect("metrics plan builds");
    let mut calc = MetricsCalculator::new(plan, 900, &config).expect("calculator builds");

    let row = row();
    calc.accumulate_row(&row).expect("warm-up row");

    let allocated = allocations_during(|| {
        for _ in 0..100 {
            calc.accumulate_row(&row).expect("row");
        }
    });
    assert_eq!(
        allocated, 0,
        "the steady-state row fold must reuse the pre-sized slots and ring"
    );
}
