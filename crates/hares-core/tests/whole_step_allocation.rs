#![cfg(not(feature = "observe"))]
//! The whole-step allocation assertion (the contributor platform's E2
//! spec): a fully loaded dwelling steps between two allocation-counter
//! reads and the window's delta is pinned at its exact named bound,
//! with the observe feature off (the observe build's per-step port
//! snapshots and thermal-update clones are their own recorded class,
//! not this assertion's subject).
//!
//! The counter is the workspace's shared counting allocator (the
//! per-thread call counter, deallocation does not decrement), installed
//! by this test binary alone; the library never installs one. The delta
//! between two reads is therefore the exact number of allocations the
//! thread made across the window's steps, and the assertion is exact:
//! not a threshold, a named number.
//!
//! The driver is [`Dwelling::step_into`], the into-form the run's own
//! step loop and the fleet's per-dwelling loop step through (one
//! reused result written in place): the by-value `step()` keeps its
//! frozen by-value contract and pays its documented fresh result per
//! call, so the assertion's driver is the run's shape, not the
//! wrapper's.
//!
//! The step path's per-step sites this assertion owns were removed in
//! the row's series (the fluid solver's per-step scratch, the humidity
//! alpha telemetry's per-step rebuild, the gas water heater's
//! heat-injection buffer, the cooling equipment's SHR telemetry write,
//! the BMS's per-step action writes); the profiling instrument records
//! the count they removed. The lazy capacity fills the steady state
//! still paid were moved to construction in the same series: the
//! dispatcher's priority queues and the actor dispatch buffer (one
//! step's queued-request bound), the EV composer's action label (the
//! composed label's bound), the rainflow counter's reversal residual
//! and daily DOD list (the measured working sets), and the HVAC speed
//! selections' capacity-fraction cache (config-frozen data, computed at
//! the first selection). What the windows still count are the named
//! event classes below, each a real state change or a real event
//! record, never a per-step cost.
//!
//! The dwelling windows partition the row's five census sites across the
//! fixture set (the coverage claim, checked by each window's own
//! precondition reads):
//!
//! - the January window (the cz6b parity dwelling: heat pump both
//!   sides, battery, EV, PV, ventilation, water heater, the driver
//!   actor) pins zero: the fluid solver's scratch and the humidity
//!   alpha telemetry are per-step sites every window exercises, and
//!   this window's day carries the EV arrival, the driver's schedule
//!   events and the battery, all now zero;
//! - the June SelfConsumption window (the same dwelling, the battery's
//!   BMS in `SelfConsumption`, five warm-in days then the sixth day
//!   asserted, the SHR registration and the first cooling step landed
//!   in the warm-in) pins the BMS's decision transitions; the cooling
//!   equipment's SHR write runs in the window's steady state (twenty
//!   cooling steps, zero each);
//! - the June gas-water-heater window (the cz5a minisplit with its gas
//!   water heater, a 68-step warm-in then the asserted window) pins
//!   the gas water heater's steady state (the burner fires
//!   every window step, zero each) and the minisplit's first cooling
//!   step's SHR registration, schema adoption and capacity-cache fill
//!   (7 allocations, named in the test below; with zero curve-index
//!   clamps because the resolved per-stage curves keep the clamp from
//!   firing);
//! - the active-PV-optics windows (the cz6b parity dwelling with
//!   Martin-Ruiz IAM, a Sandia part-load inverter, an export cap, and
//!   either `OppositeSurface` or `GroundViewFactor` bifacial rear
//!   irradiance, a 96-step warm-in then 96 asserted steps) pin zero
//!   steady-state allocations;
//! - the custom-curve June cooling window (the cz5a minisplit with a
//!   dwelling-level `curves` override carrying four stages and per-stage
//!   flow-fraction bounds, a 552-step warm-in then 96 asserted steps)
//!   pins zero steady-state allocations while verifying the overridden
//!   curves surface on `hvac_stage_table` and alter runtime cooling draw;
//! - the recording-enabled January window (the cz6b parity dwelling with
//!   live `Memory` reports covering both identity and gather projections
//!   inside a single pre-sized chunk) pins zero steady-state allocations
//!   across `record_step`, cached column reads, `ReportProjection`,
//!   `RowWriter`, and `StreamingRecorder::push_row*`.
//! - the three-head multi-head mini-split window (the multi-head HPXML
//!   fixture extended with a third conditioned zone and indoor head, a
//!   memory report selecting the multi-head columns, and metrics) steps
//!   one warm-in step, then asserts zero allocations on every subsequent
//!   step across the thermostat transition and active three-head heating.
//!
//! The census (the profiling instrument, three runs per fixture,
//! identical per run): consumer_shape_900s carries 112 allocations over
//! its 35,040-step year and 3 violating steps: step 0 the maps' and
//! buffers' first inserts (104), step 1 the snapshot maps' capacity
//! settle (2), step 12,272 the first cooling step's SHR registration and
//! the snapshot's adoption of the new schema (6), and the three sum.
//! der_pv_battery_ev_900s's violating steps are the BMS's decision
//! transitions and the EV driver's day events, one to two each. A
//! deliberately introduced per-step allocation adds 96 to the January
//! window and fails it (the mutation check).
//!
//! The assertion runs in the default PR profile: each window is two to
//! seven days of its parity dwelling at 900 s, and the whole file is a
//! few seconds.

use hares_core::{Dwelling, DwellingConfig, DwellingSettings, StepResult};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ReportSpec, Selection, SimulationConfig,
    WeatherInput,
};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{ControlSignal, EndUse, IslandTransfer, telemetry_keys as tk};
use std::path::PathBuf;

mod common;

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

#[path = "../../../tests/support/ducted_hpxml.rs"]
mod ducted_hpxml;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// A window's fixture config: the parity fixture's directory at 900 s
/// steps, with the window's start time (the fixture's own when `None`), the
/// settings' battery override (the fixture's own when `None`), optional
/// reports, and an optional output chunk size override.
fn window_config(
    fixture: &str,
    start_time: Option<&str>,
    overrides: Option<serde_json::Value>,
    steps: usize,
    reports: Vec<ReportSpec>,
    output_chunk_size: Option<usize>,
) -> DwellingConfig {
    window_config_with_profile(
        fixture,
        start_time,
        overrides,
        steps,
        reports,
        output_chunk_size,
        hares_input::PhysicsProfile::default(),
    )
}

fn window_config_with_profile(
    fixture: &str,
    start_time: Option<&str>,
    overrides: Option<serde_json::Value>,
    steps: usize,
    reports: Vec<ReportSpec>,
    output_chunk_size: Option<usize>,
    physics_profile: hares_input::PhysicsProfile,
) -> DwellingConfig {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("../../tests/fixtures/parity");
    root.push(fixture);

    let config_path = root.join("config.toml");
    let config_contents =
        std::fs::read_to_string(&config_path).expect("fixture config.toml must be readable");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config.toml must parse");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config.toml must contain [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("simulation table must serialize");
    let mut sim_config =
        SimulationConfig::from_toml(&sim_toml).expect("simulation config must parse");
    let bldg_id = config_value
        .get("bldg_id")
        .and_then(|value| value.as_integer())
        .unwrap_or(1);

    if let Some(start) = start_time {
        sim_config.start_time =
            chrono::DateTime::parse_from_rfc3339(start).expect("window start time parses");
    }
    // Parity fixtures opt out of DST to match OCHRE; these allocation windows
    // exercise HARES's production default HPXML daylight-saving mode.
    sim_config.daylight_saving = hares_input::DaylightSavingMode::Hpxml;
    sim_config.time_res = chrono::Duration::seconds(900);
    sim_config.duration = chrono::Duration::seconds(900 * steps as i64);
    sim_config.reports = reports;
    sim_config.physics_profile = physics_profile;
    if let Some(chunk_size) = output_chunk_size {
        sim_config.output_chunk_size = chunk_size;
    }
    let overrides = overrides.or_else(|| {
        config_value
            .get("overrides")
            .map(|value| serde_json::to_value(value).expect("the fixture overrides must serialize"))
    });

    DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        ),
        settings: DwellingSettings::new(sim_config, overrides, bldg_id, None),
        zone_manifest: None,
    }
}

/// A window's dwelling: the parity fixture's directory at 900 s steps,
/// with the window's start time (the fixture's own when `None`), the
/// settings' battery override (the fixture's own when `None`), optional
/// reports, and an optional output chunk size override.
fn window_dwelling_with_reports(
    fixture: &str,
    start_time: Option<&str>,
    overrides: Option<serde_json::Value>,
    steps: usize,
    reports: Vec<ReportSpec>,
    output_chunk_size: Option<usize>,
) -> Dwelling {
    Dwelling::from_config(window_config(
        fixture,
        start_time,
        overrides,
        steps,
        reports,
        output_chunk_size,
    ))
    .expect("fixture dwelling must load")
}

/// A window's dwelling with no reports configured (in-memory state only).
fn window_dwelling(
    fixture: &str,
    start_time: Option<&str>,
    overrides: Option<serde_json::Value>,
    steps: usize,
) -> Dwelling {
    window_dwelling_with_reports(fixture, start_time, overrides, steps, Vec::new(), None)
}

/// The cz6b parity dwelling as the first window loads it: the fixture's
/// own January start and its `Manual` battery declaration, two days.
fn january_dwelling() -> Dwelling {
    window_dwelling("cz6b_pv_battery_ev", None, None, 192)
}

/// The June `SelfConsumption` window's dwelling: the same fixture with
/// the battery's BMS in `SelfConsumption`, seven days configured (five
/// warm-in days, the sixth asserted).
fn june_selfconsumption_dwelling() -> Dwelling {
    let overrides = serde_json::json!({
        "Battery": {"bms_mode": "{\"SelfConsumption\": {\"min_soc\": 0.1, \"max_soc\": 0.95, \"solar_only_charging\": false}}"}
    });
    window_dwelling(
        "cz6b_pv_battery_ev",
        Some("2023-06-01T00:00:00-07:00"),
        Some(overrides),
        672,
    )
}

/// The June gas-water-heater window's dwelling: the cz5a minisplit
/// fixture (the gas water heater, the draft-inducer fan), seven days
/// configured (68 warm-in steps, then 96 asserted).
fn june_gas_water_heater_dwelling() -> Dwelling {
    window_dwelling(
        "cz5a_minisplit_gas_wh",
        Some("2023-06-01T00:00:00-07:00"),
        None,
        672,
    )
}

/// Steps `count` steps, asserting each succeeds.
fn step_n(dwelling: &mut Dwelling, step_result: &mut StepResult, count: usize, label: &str) {
    for step in 0..count {
        dwelling
            .step_into(step_result)
            .unwrap_or_else(|err| panic!("{label} step {step} must succeed: {err:?}"));
    }
}

/// The whole-step allocation assertion, the January window: after the
/// one-day warm-in, 96 steps between two allocation-counter reads
/// allocate exactly zero.
///
/// The window's day carries the row's named events in their removed or
/// pre-sized forms: the EV driver's 18:00 arrival (step 168: the
/// dispatch buffers, the composer's label and the rainflow buffers are
/// construction-sized), the battery's held decision, the schedule
/// events. Every step is exactly zero, so the bound is zero; a new
/// per-step site (96) or a new event class moves this number and fails
/// the assertion.
#[test]
fn the_whole_step_allocates_nothing_between_the_two_counter_reads() {
    let mut dwelling = january_dwelling();
    let mut step_result = StepResult::default();

    // The warm-in: the window's preceding 96 steps pay the run's
    // one-time fills (the maps' and buffers' first inserts, the lazily
    // registered telemetry channels at their first event, the scheduler
    // plan's first build). The asserted window starts after them.
    step_n(&mut dwelling, &mut step_result, 96, "warm-in");
    let before = thread_allocations()
        .expect("this test binary installs the counting allocator; the read is Some");

    step_n(&mut dwelling, &mut step_result, 96, "asserted");
    let after = thread_allocations()
        .expect("this test binary installs the counting allocator; the read is Some");

    assert_eq!(
        after - before,
        0,
        "the whole step allocated {} times over the 96 steps after the \
         warm-in: the step loop's steady state must allocate nothing; the \
         named events in this window's day (the EV driver's 18:00 arrival, \
         the battery's held decision) are construction-sized or removed",
        after - before,
    );
}

/// The single-step form of the January assertion: one step between the
/// two reads, allocating exactly zero. The 96-step window above could
/// in principle hide a negative site against a positive one; the
/// single-step window cannot.
#[test]
fn one_whole_step_between_the_reads_allocates_exactly_the_named_bound() {
    let mut dwelling = january_dwelling();
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 96, "warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 1, "asserted single");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "one whole step allocated {} times: the step loop's steady state \
         must allocate nothing",
        after - before,
    );
}

/// The active-DST allocation witness's dwelling: the cz6b parity dwelling
/// with an explicit civil timezone and a summer start, so every asserted
/// step carries a nonzero daylight-saving offset.
fn june_civil_time_dwelling() -> Dwelling {
    let mut config = window_config(
        "cz6b_pv_battery_ev",
        Some("2023-06-01T00:00:00-07:00"),
        None,
        672,
        Vec::new(),
        None,
    );
    config.settings.sim_config.civil_timezone = Some("America/Denver".to_string());
    Dwelling::from_config(config).expect("the civil-time dwelling builds")
}

/// The active-DST steady-state allocation witness: a dwelling whose every
/// asserted step carries a nonzero daylight-saving offset steps without
/// allocating. The per-step civil offset is derived from the standard-time
/// instant on the stack, so activating DST adds no heap site to the step.
#[test]
fn the_active_dst_step_allocates_nothing_in_steady_state() {
    let mut dwelling = june_civil_time_dwelling();
    let mut step_result = StepResult::default();

    // The warm-in runs past the fixture's one-time first-cooling telemetry
    // registration (an absolute-step event, not a per-step cost).
    step_n(&mut dwelling, &mut step_result, 576, "civil-time warm-in");
    assert_eq!(
        dwelling.latest_env().dst_offset_secs,
        3600,
        "the asserted window must run with daylight saving active"
    );
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "civil-time asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the active-DST step allocated {} times over the 96 steps after the \
         warm-in: deriving the per-step civil offset must stay allocation-free",
        after - before,
    );
    assert_eq!(
        dwelling.latest_env().dst_offset_secs,
        3600,
        "the asserted window must stay inside daylight saving"
    );
}

/// The June `SelfConsumption` window: after the warm-in, which runs
/// 480 steps so the cooling run's first step (its SHR registration)
/// stays behind it, the window's 96 steps
/// allocate exactly eight, and each one is named.
///
/// The eight are the BMS's `SelfConsumption` decision transitions across
/// the window (the decide/re-evaluation content-change writes; the
/// count is value-dependent on the June load trajectory and re-pinned
/// when physics changes move the transitions, never loosened). The
/// fixture declares `<DSTObserved>true</DSTObserved>` and the window runs
/// inside the US window, so the civil clock shifts the schedule an hour
/// and the decision transitions land at different steps than they would on
/// standard time. The window's cooling steps (the SHR telemetry write's
/// steady state) allocate exactly zero each.
#[test]
fn the_june_selfconsumption_steps_pin_their_named_event_writes() {
    let mut dwelling = june_selfconsumption_dwelling();
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 480, "warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "asserted");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        8,
        "the June SelfConsumption window allocated {} times over the 96 \
         steps after the warm-in: the named events are the BMS's decision \
         transitions (the window's decide/re-evaluation content-change \
         writes); anything else moves this bound and must be named",
        after - before,
    );
}

/// The June gas-water-heater window: after the warm-in (68 steps, landing
/// on the first cooling step), the window's 96 steps allocate exactly 7, all
/// on that first cooling step. The fixture declares
/// `<DSTObserved>true</DSTObserved>` and the window runs inside the US
/// window, so the civil clock shifts the schedule an hour. Overhang shading
/// lowers the window's solar gain, and the exact-Schur slab distributes its
/// absorbed solar through the full radiation network, delivering more of it
/// directly to zone air, so the mild June cooling load first turns on after 68
/// warm-in steps; the warm-in is re-pinned to that step after the combined
/// Kiva deep baseline, seasonal lead-in, live window exterior balance,
/// unified two-sided interior TARP projection, and exact-T^4 interior
/// longwave with dynamic ISO 15099 window convection.
/// The dense `Telemetry` storage makes that step's SHR registration and
/// snapshot adoption explicit, with the resolved per-stage curves keeping
/// the curve-index clamp at zero (so no clamp-source record is written):
///
/// 1. the lazily registered `shr` key's owned `String`;
/// 2. `Arc::make_mut` cloning the snapshot-shared schema: the fresh `Arc`
///    allocation plus the cloned `keys` vector and `HashTable` index;
/// 3. the schema `keys` vector growing to hold the new key;
/// 4. the snapshot adopting the new schema, its `values` vector growing by
///    one;
/// 5. the HVAC speed selections' config-frozen capacity-fraction cache
///    filling at the first cooling selection.
///
/// The gas water heater fires every window step (modulating standby and draw
/// recovery on the coarse timestep) and allocates exactly zero each: the
/// heat-injection scratch is the equipment's persistent buffer. The remaining
/// minisplit cooling steps (the SHR write's steady state and the now-filled
/// capacity cache) allocate exactly zero each.
#[test]
fn the_june_gas_water_heater_steps_pin_their_named_event_writes() {
    let mut dwelling = june_gas_water_heater_dwelling();
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 68, "warm-in");
    let clamps_before = dwelling.health().curve_index_clamps;
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 1, "first cooling");
    let after_first_cooling = thread_allocations().expect("the counting allocator is installed");
    assert!(
        step_result.hvac_cooling_w > 0.0,
        "the re-pinned warm-in must land on a cooling-active step, got {} W",
        step_result.hvac_cooling_w
    );
    assert!(
        step_result.gas_power_w > 0.0,
        "the gas water heater must be active in the asserted window"
    );
    assert_eq!(
        after_first_cooling - before,
        7,
        "the first cooling step allocated {} times: the named events are the \
         SHR registration (key string, schema clone, keys growth), the \
         snapshot's schema adoption (values growth), and the capacity-fraction \
         cache fill",
        after_first_cooling - before,
    );

    for step in 0..95 {
        step_n(&mut dwelling, &mut step_result, 1, "remaining asserted");
        assert!(
            step_result.gas_power_w > 0.0,
            "the gas water heater must remain active at asserted step {step}"
        );
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        dwelling.health().curve_index_clamps - clamps_before,
        0,
        "the June minisplit window must not clamp any per-stage curve index"
    );
    assert_eq!(
        after - after_first_cooling,
        0,
        "the 95 steps after the first cooling step allocated {} times: the \
         gas water heater, SHR telemetry and capacity cache must all be in \
         steady state",
        after - after_first_cooling,
    );
}

/// The active-PV-optics override: the cz6b fixture's battery declaration
/// plus an incidence-angle modifier, a part-load inverter, an export cap and
/// the given bifacial model on its single PV array.
fn optics_overrides(bifacial: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "Battery": {"bms_mode": "\"Manual\""},
        "PV": {
            "iam": {"model": "martin_ruiz"},
            "bifacial": bifacial,
            "inverter_efficiency": null,
            "inverter_model": {
                "model": "sandia",
                "p_dc0_w": 4200.0,
                "p_s0_w": 50.0,
                "c0_per_w": -2e-6
            },
            "inverter_capacity_w": 4000.0,
            "export_limit_w": 3000.0
        }
    })
}

/// The active-optics steady-state allocation witness: the cz6b PV dwelling
/// with an incidence-angle modifier, a part-load inverter, an export cap and
/// the given bifacial mode allocates exactly zero across the asserted window.
/// The optics live in per-array structures precomputed at init and the
/// aggregate electrical pipeline, so no step site allocates.
fn assert_optics_window_allocates_nothing(bifacial: serde_json::Value) {
    let mut dwelling = window_dwelling(
        "cz6b_pv_battery_ev",
        None,
        Some(optics_overrides(bifacial)),
        192,
    );
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 96, "optics warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "optics asserted");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the active-PV-optics step allocated {} times over the 96 steps after \
         the warm-in; every precomputation belongs to init",
        after - before,
    );
}

/// The HPXML resolver's own PV defaults (RoofMounted NOCT, Physical IAM and
/// the PVWatts part-load inverter with its derived 1.10 DC:AC rating) run a
/// sunlit summer window with zero steady-state allocations.
#[test]
fn the_hpxml_default_pv_step_allocates_nothing_in_steady_state() {
    let mut dwelling = window_dwelling(
        "cz6b_pv_battery_ev",
        Some("2023-06-01T00:00:00-07:00"),
        None,
        192,
    );
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 96, "hpxml-pv warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "hpxml-pv asserted");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the HPXML default PV step allocated {} times over the 96 steps after \
         the warm-in; its optics and inverter are resolved at init",
        after - before,
    );
}

/// The `OppositeSurface` bifacial mode's steady-state allocation witness.
#[test]
fn the_active_opposite_surface_optics_step_allocates_nothing_in_steady_state() {
    assert_optics_window_allocates_nothing(
        serde_json::json!({"model": "opposite_surface", "bifaciality_factor": 0.8}),
    );
}

/// The `GroundViewFactor` bifacial mode's steady-state allocation witness.
#[test]
fn the_active_ground_view_factor_optics_step_allocates_nothing_in_steady_state() {
    assert_optics_window_allocates_nothing(serde_json::json!({
        "model": "ground_view_factor",
        "bifaciality_factor": 0.75,
        "ground_clearance_m": 1.0
    }));
}

/// The cz5a minisplit fixture's June window with the cooler's curve set
/// overridden by a custom multi-stage set carrying per-stage flow-fraction
/// bounds, so the step loop exercises the custom per-stage curves.
fn custom_curve_cooling_dwelling() -> Dwelling {
    let overrides = serde_json::json!({
        "MSHP Cooler": {
            "curves": {
                "stages": [
                    {
                        "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "bounds": {"ff_min": 0.50, "ff_max": 1.50}
                    },
                    {
                        "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "bounds": {"ff_min": 0.55, "ff_max": 1.45}
                    },
                    {
                        "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "bounds": {"ff_min": 0.60, "ff_max": 1.40}
                    },
                    {
                        "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                        "bounds": {"ff_min": 0.65, "ff_max": 1.35}
                    }
                ]
            }
        }
    });
    let config = window_config(
        "cz5a_minisplit_gas_wh",
        Some("2023-06-01T00:00:00-07:00"),
        Some(overrides),
        672,
        Vec::new(),
        None,
    );
    Dwelling::from_config(config).expect("the custom-curve dwelling builds")
}

/// The custom-curve cooling window: after a 552-step warm-in that covers the
/// cooler's first cooling step, 96 steps between two allocation-counter
/// reads allocate exactly zero. Cooling runs inside the asserted window, and
/// the four temperature-curve stages cover every runtime stage without a
/// curve index clamp.
#[test]
fn the_custom_multi_stage_curve_steps_allocate_nothing() {
    let mut dwelling = custom_curve_cooling_dwelling();
    let table = dwelling
        .hvac_stage_table("MSHP Cooler")
        .expect("the overridden minisplit cooler exposes a stage table");
    let reported_curves = table
        .curves
        .expect("dwelling hvac_stage_table reflects the overridden curves");
    assert_eq!(reported_curves.stages.len(), 4);
    assert_eq!(
        reported_curves.stages[0].capacity_ft,
        Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0])
    );
    assert_eq!(
        reported_curves.stages[0]
            .bounds
            .as_ref()
            .and_then(|b| b.ff_min),
        Some(0.50),
        "stage 0 flow bound must reflect the dwelling-level override"
    );
    assert_eq!(
        reported_curves.stages[3]
            .bounds
            .as_ref()
            .and_then(|b| b.ff_max),
        Some(1.35),
        "stage 3 flow bound must reflect the dwelling-level override"
    );

    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 552, "warm-in");

    let ran = dwelling.equipment().iter().any(|eq| {
        eq.descriptor().name == "MSHP Cooler"
            && eq
                .telemetry()
                .contains_key(hares_types::telemetry_keys::SHR)
    });
    assert!(
        ran,
        "the custom-curve cooler must have cooled during the warm-in; otherwise \
         the asserted window never exercises its per-stage curves"
    );

    let clamps_before = dwelling.health().curve_index_clamps;
    let before = thread_allocations().expect("the counting allocator is installed");
    let mut cooling_steps = 0;
    let mut custom_net_electric_w = 0.0;
    for step in 0..96 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("asserted step {step} must succeed: {err:?}"));
        cooling_steps += usize::from(step_result.hvac_cooling_w > 0.0);
        custom_net_electric_w += step_result.net_electric_power_w;
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert!(
        cooling_steps > 0,
        "the asserted window must execute the custom cooler's stage curves"
    );
    assert_eq!(
        dwelling.health().curve_index_clamps - clamps_before,
        0,
        "the four temperature-curve stages must cover every runtime stage"
    );
    assert_eq!(
        after - before,
        0,
        "the custom multi-stage curve steps allocated {} times over the 96 \
         steps after the warm-in; the per-stage curves and their bounds must \
         stay allocation-free in the step loop",
        after - before,
    );

    // Confirm the override materially reached runtime rather than silently
    // running shipped curves: step the same window without the override and
    // verify the summed electrical draw diverges.
    let mut baseline = june_gas_water_heater_dwelling();
    let mut baseline_result = StepResult::default();
    step_n(&mut baseline, &mut baseline_result, 552, "baseline warm-in");
    let mut baseline_net_electric_w = 0.0;
    for step in 0..96 {
        baseline
            .step_into(&mut baseline_result)
            .unwrap_or_else(|err| panic!("baseline step {step} must succeed: {err:?}"));
        baseline_net_electric_w += baseline_result.net_electric_power_w;
    }
    assert!(
        (custom_net_electric_w - baseline_net_electric_w).abs() > 1_000.0,
        "custom curves must change runtime electrical draw relative to shipped curves \
         (custom={custom_net_electric_w}, baseline={baseline_net_electric_w})"
    );
}

/// Recording-enabled steady-state allocation witness: configures real `Memory`
/// reports covering both `ReportProjection::Identity` (`verbosity = 2`) and
/// `ReportProjection::Gather` (`verbosity = 1`) inside a chunk larger than the
/// 192-step horizon (so no mid-window Arrow chunk flush runs), warms in 96
/// steps, and asserts zero allocations across the next 96 steps while proving
/// both reports recorded all 192 rows.
#[test]
fn the_whole_step_with_memory_reports_allocates_nothing_in_steady_state() {
    let reports = vec![
        ReportSpec {
            name: "full".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::Timestep,
            destination: Destination::Memory,
        },
        ReportSpec {
            name: "summary".to_string(),
            selection: Selection::Verbosity(1),
            frequency: Frequency::Timestep,
            destination: Destination::Memory,
        },
    ];
    let mut dwelling =
        window_dwelling_with_reports("cz6b_pv_battery_ev", None, None, 192, reports, Some(256));
    let mut step_result = StepResult::default();

    step_n(&mut dwelling, &mut step_result, 96, "recording warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "recording asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the recording-enabled steady-state step path allocated {} times over 96 steps",
        after - before,
    );

    let result = dwelling.finish().expect("finish runs");
    assert_eq!(result.reports.len(), 2, "both configured reports finish");
    for report in &result.reports {
        let batch_rows: usize = report.batches().iter().map(|b| b.num_rows()).sum();
        assert_eq!(
            report.rows, 192,
            "report '{}' must record all 192 steps",
            report.name
        );
        assert_eq!(
            batch_rows, 192,
            "report '{}' must flush all 192 rows into batches",
            report.name
        );
    }
}

/// The verbosity-7 recording-enabled steady-state allocation witness: the
/// same window and warm-in as the verbosity-2 witness, with the setpoint
/// chain columns present, so the axis-specific setpoint reads, the
/// setpoint-column writes, and the unmet-load evaluation are all on the
/// asserted path. The steady-state step still allocates nothing.
#[test]
fn the_whole_step_with_setpoint_chain_reports_allocates_nothing_in_steady_state() {
    let reports = vec![ReportSpec {
        name: "full".to_string(),
        selection: Selection::Verbosity(7),
        frequency: Frequency::Timestep,
        destination: Destination::Memory,
    }];
    let mut dwelling =
        window_dwelling_with_reports("cz6b_pv_battery_ev", None, None, 192, reports, Some(256));
    let mut step_result = StepResult::default();

    step_n(
        &mut dwelling,
        &mut step_result,
        96,
        "setpoint-chain warm-in",
    );
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(
        &mut dwelling,
        &mut step_result,
        96,
        "setpoint-chain asserted",
    );
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the setpoint-chain recording step allocated {} times over 96 steps",
        after - before,
    );

    let result = dwelling.finish().expect("finish runs");
    assert_eq!(result.reports.len(), 1, "the configured report finishes");
    assert_eq!(
        result.reports[0].rows, 192,
        "the report records all 192 steps"
    );
}

/// A hybrid (DC-coupled PV behind the battery's own inverter) plus standalone
/// PV on a declared site export limit at 900 s steps: the coordinated site
/// pipeline's allocation fixture, including both PV scratch vectors.
fn coordinated_hybrid_dwelling(steps: usize) -> Dwelling {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut sim_config = SimulationConfig::from_toml(
        "start_time = \"2023-06-01T10:00:00-07:00\"\nduration = 3600\ntime_res = 900",
    )
    .expect("the sim config parses");
    sim_config.duration = chrono::Duration::seconds(900 * steps as i64);
    sim_config.grid.site_export_limit_w = Some(0.0);
    // A Manual battery idles and seeds no management actor, so the asserted
    // window isolates the coordinated pipeline's own per-step path from the
    // BMS decision transitions the SelfConsumption window owns.
    let overrides = serde_json::json!({
        "Battery": {
            "bms_mode": "\"Manual\"",
            "dc_pv": {"capacity_w": 8000.0, "tilt_deg": 20.0, "azimuth_deg": 180.0},
            "inverter_ac_limit_w": 5000.0
        }
    });
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(
            root.join("../../tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        ),
        schedule: Some(InputSource::Path(
            root.join("../../data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("../../data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("../../python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, Some(overrides), 1, None),
        zone_manifest: None,
    })
    .expect("the coordinated hybrid dwelling builds")
}

/// The coordinated site pipeline's steady state: after the warm-in fills its
/// pre-allocated Phase-1 and Phase-4 scratch, a hybrid dwelling on a site
/// export limit steps without allocating.
#[test]
fn the_coordinated_site_step_allocates_nothing_in_steady_state() {
    let mut dwelling = coordinated_hybrid_dwelling(320);
    let mut step_result = StepResult::default();

    // The warm-in runs past the fixture's one-time first-cooling telemetry
    // registration (an absolute-step event, not a per-step cost).
    step_n(&mut dwelling, &mut step_result, 200, "coordinated warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "coordinated asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the coordinated site step allocated {} times over the 96 steps after \
         the warm-in: the Phase-1 and Phase-4 scratch must be pre-allocated \
         and the per-step paths allocation-free",
        after - before,
    );
}

/// A synthetic multi-bus dwelling: a main-bus load, a sub-bus load, and an
/// inline battery backing the sub-bus. The bus state, island formation, and
/// the coordinated storage order all run on the step path. `bypass` makes the
/// inline battery an inline bypass UPS (input on MAIN) so the pass-through
/// path runs too. A verbosity-0 `Memory` report is configured, so the
/// conditional per-bus and per-component output columns record on the step
/// path under the same allocation assertion.
fn multi_bus_dwelling(tag: &str, bypass: bool) -> Dwelling {
    multi_bus_dwelling_with_transfer(tag, bypass, IslandTransfer::StepLag)
}

/// [`multi_bus_dwelling`] with an explicit island transfer policy.
fn multi_bus_dwelling_with_transfer(
    tag: &str,
    bypass: bool,
    island_transfer: IslandTransfer,
) -> Dwelling {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
    use hares_types::BusId;

    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    common::write_synthetic_dwelling_toml(&toml_path, 9412, 12000, Some(0));
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

    let env = dwelling.latest_env().clone();
    common::add_scheduled_load(
        &mut dwelling,
        "MainLoad",
        1000.0,
        BusId::MAIN,
        "ScheduledLoad",
    );
    common::add_scheduled_load(&mut dwelling, "SubLoad", 500.0, BusId(1), "ScheduledLoad");

    let cfg = BatteryConfig {
        backed_buses: Some(vec![BusId(1)]),
        standby_power_w: None,
        bypass_mode: bypass,
        bypass_efficiency: bypass.then_some(1.0),
        bypass_charge_limit_w: bypass.then_some(0.0),
        island_transfer,
        ..common::default_test_battery_config()
    };
    let mut config =
        EquipmentConfig::from_typed("SubBattery".to_string(), "Battery".to_string(), cfg).unwrap();
    config.electrical_bus_id = if bypass { BusId::MAIN } else { BusId(1) };
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    dwelling.add_equipment(Box::new(bat)).expect("add battery");
    dwelling
}

/// The multi-bus step's steady state: after the first step fills the
/// pre-allocated sub-bus state, component scratch, and bottom-up order, a
/// multi-bus dwelling steps without allocating.
#[test]
fn the_multi_bus_step_allocates_nothing_in_steady_state() {
    let mut dwelling = multi_bus_dwelling("multi-bus-alloc", false);
    let mut step_result = StepResult::default();

    step_n(&mut dwelling, &mut step_result, 5, "multi-bus warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "multi-bus asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the multi-bus step allocated {} times over the 96 steps after the \
         warm-in: the sub-bus grid state, the component solve, the bottom-up \
         storage order, and the per-bus output columns must all be \
         pre-allocated",
        after - before,
    );
}

/// An `Immediate` island transfer's transition step is likewise
/// allocation-free in steady state: the transfer-fraction resolution, the
/// per-bus energization pass, and the switchover-unserved booking all run
/// over pre-allocated state.
#[test]
fn the_immediate_transfer_step_allocates_nothing_in_steady_state() {
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut dwelling = multi_bus_dwelling_with_transfer("immediate-alloc", false, transfer);
    let mut step_result = StepResult::default();

    step_n(&mut dwelling, &mut step_result, 5, "immediate warm-in");
    dwelling
        .set_grid_voltage(0.0)
        .expect("the override is in contract");
    let before = thread_allocations().expect("the counting allocator is installed");
    // The transfer step itself, then the formed-island steps.
    step_n(&mut dwelling, &mut step_result, 97, "immediate asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the immediate-transfer path allocated {} times over the transfer and 96 \
         formed-island steps: the transfer-fraction resolution and the \
         switchover-unserved booking must be pre-allocated",
        after - before,
    );
}

/// An inline bypass UPS's pass-through step is likewise allocation-free in
/// steady state: the downstream-load scan, the pass-through rating check, and
/// the recharge commit all run over pre-allocated state.
#[test]
fn the_bypass_ups_step_allocates_nothing_in_steady_state() {
    let mut dwelling = multi_bus_dwelling("bypass-ups-alloc", true);
    let mut step_result = StepResult::default();

    step_n(&mut dwelling, &mut step_result, 5, "bypass warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "bypass asserted");
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the bypass UPS step allocated {} times over the 96 steps after the \
         warm-in: the pass-through scan and recharge must be pre-allocated",
        after - before,
    );
}

/// A multi-system partial-fraction dwelling: the `base-hvac-multiple.xml`
/// sample with every heating served fraction halved (aggregate 0.5), so the
/// ten-member sequential heating group carries a live virtual residual. The
/// dwelling runs on the Denver January weather at 900 s.
fn sequential_multi_system_dwelling(steps: usize) -> Dwelling {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source = root.join("../../tests/fixtures/hpxml/ochre_samples/base-hvac-multiple.xml");
    let xml = std::fs::read_to_string(&source).expect("base-hvac-multiple.xml reads");
    let edited = xml.replace(
        "<FractionHeatLoadServed>0.1</FractionHeatLoadServed>",
        "<FractionHeatLoadServed>0.05</FractionHeatLoadServed>",
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = dir.path().join("home.xml");
    std::fs::write(&hpxml, edited).expect("the edited HPXML writes");

    let mut sim_config = SimulationConfig::from_toml(
        "start_time = \"2023-01-15T00:00:00-07:00\"\nduration = 3600\ntime_res = 900",
    )
    .expect("the sim config parses");
    sim_config.duration = chrono::Duration::seconds(900 * steps as i64);
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: None,
        weather: WeatherInput::Path(
            root.join("../../data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("../../python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the multi-system dwelling builds")
}

/// Steps a two-stage HPXML heat pump at 900 s through a warm-in and an
/// asserted window, confirming the asserted window actually executes the
/// discrete ideal bracket with a fractional top-stage weight and allocates
/// nothing.
fn assert_discrete_ideal_window_allocates_nothing(
    label: &str,
    capacity_btu_h: f64,
    outdoor_c: f64,
    overrides: serde_json::Value,
    end_use: EndUse,
) {
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
        &hvac_assembled::two_stage_air_source_heat_pump(capacity_btu_h),
        outdoor_c,
        overrides,
        chrono::Duration::seconds(900),
    );
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 40, label);
    let before = thread_allocations().expect("the counting allocator is installed");
    let mut active_steps = 0usize;
    let mut mid_bracket_steps = 0usize;
    for step in 0..32 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("{label} asserted step {step} must succeed: {err:?}"));
        let delivered_w = if end_use == EndUse::HVAC_HEATING {
            step_result.hvac_heating_w
        } else {
            step_result.hvac_cooling_w
        };
        if delivered_w <= 1e-6 {
            continue;
        }
        active_steps += 1;
        let speed =
            hvac_assembled::hvac_telemetry(&dwelling, &end_use, tk::SPEED_INDEX).unwrap_or(-1.0);
        let speed_frac =
            hvac_assembled::hvac_telemetry(&dwelling, &end_use, tk::SPEED_FRAC).unwrap_or(-1.0);
        if speed == 0.0 && speed_frac > 0.0 && speed_frac < 1.0 {
            mid_bracket_steps += 1;
        }
    }
    let after = thread_allocations().expect("the counting allocator is installed");

    assert!(
        active_steps > 0,
        "{label}: the asserted window must run the equipment"
    );
    assert!(
        mid_bracket_steps > 0,
        "{label}: the asserted window must execute the discrete ideal bracket"
    );
    assert_eq!(
        after - before,
        0,
        "{label}: the discrete two-stage ideal step allocated {} times over 32 \
         steady-state steps; the bracket blend and curve evaluation must stay \
         allocation-free",
        after - before,
    );
}

/// The discrete two-stage ideal heating witness: after the warm-in, the
/// mid-bracket heating steps allocate nothing.
#[test]
fn the_discrete_two_stage_ideal_heating_step_allocates_nothing_in_steady_state() {
    assert_discrete_ideal_window_allocates_nothing(
        "discrete ideal heating",
        4000.0,
        5.0,
        serde_json::json!({"ASHP Heater": {"er_lockout_temp_c": 100.0}}),
        EndUse::HVAC_HEATING,
    );
}

/// The discrete two-stage ideal cooling witness: after the warm-in, the
/// mid-bracket cooling steps allocate nothing.
#[test]
fn the_discrete_two_stage_ideal_cooling_step_allocates_nothing_in_steady_state() {
    assert_discrete_ideal_window_allocates_nothing(
        "discrete ideal cooling",
        6000.0,
        40.0,
        serde_json::json!({}),
        EndUse::HVAC_COOLING,
    );
}

/// The sequential-allocation steady state: after a two-day warm-in fills the
/// group scratch (the per-member done flags, the per-group done flags, and the
/// first-step telemetry registrations of every member), a partial-fraction
/// multi-system dwelling steps its active January ten-member heating cascade
/// and live virtual residual (with its six-member cooling group present in the
/// plan but inactive in winter) without allocating. The residual-active steps
/// are counted so a window that never exercised the virtual remainder fails
/// loudly instead of passing vacuously.
#[test]
fn the_sequential_multi_system_step_allocates_nothing_in_steady_state() {
    let mut dwelling = sequential_multi_system_dwelling(288);
    let mut step_result = StepResult::default();

    step_n(&mut dwelling, &mut step_result, 192, "sequential warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    let mut residual_steps = 0usize;
    for step in 0..96 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("sequential asserted step {step} fails: {err:?}"));
        residual_steps += usize::from(
            dwelling
                .thermal_solver()
                .component_gains()
                .residual_ideal_hvac_w
                > 0.0,
        );
    }
    let after = thread_allocations().expect("the counting allocator is installed");

    assert!(
        residual_steps > 0,
        "the asserted window must exercise the sequential residual"
    );
    assert_eq!(
        after - before,
        0,
        "the sequential multi-system step allocated {} times over the 96 steps \
         after the warm-in: the group scratch, the shared-prefix solve, the \
         per-member cascade, and the residual injection must all be \
         pre-allocated",
        after - before,
    );
}

/// Active IEEE 1547-2018 Volt-VAR and Volt-Watt steady-state allocation guard:
/// runs the `cz6b_pv_battery_ev` multi-DER roster (PV, Battery, V2G EV) with
/// both voltage-response curves active at `1.08 pu` (driving Volt-VAR reactive
/// absorption, Volt-Watt active curtailment, VA-circle limiting, reactive
/// headroom clamping, signed storage composition, and resolved priority
/// refresh on every step). After a two-day warm-in settles one-time
/// registrations, the 96-step window must allocate nothing while proving
/// active DER voltage response on all three DERs.
#[test]
fn the_active_der_voltage_response_step_allocates_nothing_in_steady_state() {
    use hares_types::{ControlSignal, telemetry_keys as tk};

    let profile = common::der_voltage_profile(5.0);
    let mut dwelling =
        common::build_multi_der_dwelling("2023-06-01T00:00:00-07:00", 288 * 900, 900, &profile);
    let (pv_name, bat_name, ev_name) = common::multi_der_names(&dwelling);

    // Confirm all three DERs carry both Volt-VAR and Volt-Watt curves.
    for name in [&pv_name, &bat_name, &ev_name] {
        let entry = dwelling
            .resolved_model()
            .equipment
            .iter()
            .find(|e| &e.name == name)
            .unwrap_or_else(|| panic!("{name} must be in resolved_model"));
        let der = entry
            .der_1547
            .unwrap_or_else(|| panic!("{name} must carry a resolved der_1547 profile"));
        assert!(der.volt_var.is_some(), "{name} must configure Volt-VAR");
        assert!(der.volt_watt.is_some(), "{name} must configure Volt-Watt");
    }

    dwelling
        .set_grid_voltage(1.08)
        .expect("overvoltage override accepted");
    dwelling
        .apply_control_validated(
            &bat_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -2_000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("battery discharge setpoint accepted");
    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -3_000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("EV export setpoint accepted");

    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 192, "DER warm-in");

    let mut pv_vv_steps = 0usize;
    let mut bat_vv_steps = 0usize;
    let mut ev_vv_steps = 0usize;
    let mut vw_active_steps = 0usize;
    let mut nonzero_q_steps = 0usize;

    let before = thread_allocations().expect("the counting allocator is installed");
    for step in 0..96 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("DER asserted step {step} fails: {err:?}"));
        let mut net_q_var = 0.0;
        for eq in dwelling.equipment() {
            net_q_var += eq.core_output().flows.reactive_power_var.unwrap_or(0.0);
            let name = eq.descriptor().name.as_str();
            let vv = eq.telemetry().get(tk::DER1547_VV_Q_PU).unwrap_or(0.0);
            let vw = eq.telemetry().get(tk::DER1547_VW_LIMIT_PU).unwrap_or(0.0);
            let src = eq.telemetry().get(tk::Q_SOURCE).unwrap_or(0.0);
            if name == pv_name && vv.abs() > 0.1 && (src - 4.0).abs() < 1e-9 {
                pv_vv_steps += 1;
            }
            if name == bat_name && vv.abs() > 0.1 && (src - 4.0).abs() < 1e-9 {
                bat_vv_steps += 1;
            }
            if name == ev_name && vv.abs() > 0.1 && (src - 4.0).abs() < 1e-9 {
                ev_vv_steps += 1;
            }
            if (name == pv_name || name == bat_name || name == ev_name) && vw > 0.0 && vw < 1.0 {
                vw_active_steps += 1;
            }
        }
        if net_q_var.abs() > 100.0 {
            nonzero_q_steps += 1;
        }
    }
    let after = thread_allocations().expect("the counting allocator is installed");

    assert!(
        pv_vv_steps > 0 && bat_vv_steps > 0 && ev_vv_steps > 0,
        "precondition: all three DERs must run active Volt-VAR during the window \
         (pv={pv_vv_steps}, bat={bat_vv_steps}, ev={ev_vv_steps})"
    );
    assert!(
        vw_active_steps > 0,
        "precondition: Volt-Watt ceiling must be active during the window"
    );
    assert!(
        nonzero_q_steps > 0,
        "precondition: dwelling must carry nonzero reactive power during the window"
    );
    assert_eq!(
        after - before,
        0,
        "the active DER Volt-VAR / Volt-Watt step allocated {} times over 96 \
         steady-state steps",
        after - before,
    );
}

/// The overlap-only companion interlock path: with an explicit overlapping
/// ASHP pair active (cooler running below the heater's crankcase threshold),
/// a steady-state step pays zero allocations while forwarding the cooler's
/// delivered runtime fraction to the paired heater.
#[test]
fn the_overlapping_companion_interlock_step_allocates_nothing_in_steady_state() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0);
    let overrides = serde_json::json!({"ASHP Cooler": {"min_oat_cooling_c": 0.0}});
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
        &hpxml,
        5.0,
        overrides,
        chrono::Duration::seconds(900),
    );
    dwelling
        .apply_control_validated(
            "ASHP Cooler",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(10.0),
                deadband_c: None,
            },
            None,
        )
        .expect("the cooler accepts the cooling override");
    dwelling
        .apply_control_validated(
            "ASHP Heater",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(5.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the heater accepts the off heating override");

    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 2, "interlock warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    dwelling
        .step_into(&mut step_result)
        .expect("the overlapping interlock step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");

    let cooler_rtf = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Cooler")
        .expect("the cooler is live")
        .telemetry()
        .get(tk::RUNTIME_FRACTION)
        .unwrap_or(0.0);
    let crankcase_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .expect("the heater is live")
        .telemetry()
        .get(tk::CRANKCASE_KW)
        .unwrap_or(f64::NAN);
    assert!(
        cooler_rtf > 0.0 && (crankcase_w - 50.0 * (1.0 - cooler_rtf)).abs() < 1e-6,
        "the asserted step must exercise the active interlock: rtf={cooler_rtf}, crankcase={crankcase_w}"
    );
    assert_eq!(
        after - before,
        0,
        "the overlapping companion interlock step allocated {} times: the pair \
         map is roster-frozen and forwarding must not allocate",
        after - before,
    );
}

/// The synthetic HPXML dynamic-duct steady-state allocation witness: both
/// duct geometries through a cold-snap heating window and a summer cooling
/// window allocate nothing after the warm-in while duct delivery is active.
#[test]
fn the_hpxml_dynamic_duct_step_allocates_nothing_in_steady_state() {
    for geometry in ducted_hpxml::DuctGeometry::all() {
        for (season, plant, outdoor_c, end_use) in [
            (
                "winter",
                ducted_hpxml::cold_snap_heat_pump_plant(),
                -30.0,
                EndUse::HVAC_HEATING,
            ),
            (
                "summer",
                ducted_hpxml::multi_stage_cooling_plant(),
                40.0,
                EndUse::HVAC_COOLING,
            ),
        ] {
            let hpxml = ducted_hpxml::synthetic_hpxml(&geometry, plant);
            let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, outdoor_c);
            let mut step_result = StepResult::default();
            step_n(&mut dwelling, &mut step_result, 16, "dynamic duct warm-in");
            let before = thread_allocations().expect("the counting allocator is installed");
            let mut active_steps = 0usize;
            let mut dynamic_steps = 0usize;
            for step in 0..32 {
                dwelling.step_into(&mut step_result).unwrap_or_else(|err| {
                    panic!(
                        "{} {season} dynamic duct asserted step {step} must succeed: {err:?}",
                        geometry.name
                    )
                });
                let delivered = if end_use == EndUse::HVAC_HEATING {
                    step_result.hvac_heating_w
                } else {
                    step_result.hvac_cooling_w
                };
                if delivered.abs() > 1e-6 {
                    active_steps += 1;
                }
                let infiltration =
                    hvac_assembled::hvac_telemetry(&dwelling, &end_use, tk::DUCT_INFILTRATION_W)
                        .unwrap_or(0.0);
                if infiltration.abs() > 1e-9 {
                    dynamic_steps += 1;
                }
            }
            let after = thread_allocations().expect("the counting allocator is installed");
            assert!(
                active_steps > 0,
                "{} {season}: the asserted window must run the dynamic ducted unit",
                geometry.name
            );
            assert!(
                dynamic_steps > 0,
                "{} {season}: the asserted window must execute the dynamic duct model",
                geometry.name
            );
            assert_eq!(
                after - before,
                0,
                "{} {season}: the dynamic duct HPXML step allocated {} times over 32 \
                 steady-state steps; dynamic duct preparation, evaluation, and \
                 telemetry must stay allocation-free",
                geometry.name,
                after - before,
            );
        }
    }
}

/// The dynamic-ducted furnace and whole-building ventilation preview share
/// the same steady-state allocation contract: once warm, a step that runs
/// the furnace through the dynamic duct model while the ventilation preview
/// feeds the duct airflow context allocates nothing.
#[test]
fn the_dynamic_furnace_and_ventilation_preview_step_allocates_nothing_in_steady_state() {
    const FURNACE_PLANT: &str = r#"<HVACPlant>
      <PrimarySystems>
        <PrimaryHeatingSystem idref="HeatingSystem1"/>
      </PrimarySystems>
      <HeatingSystem>
        <SystemIdentifier id="HeatingSystem1"/>
        <DistributionSystem idref="HVACDistribution1"/>
        <HeatingSystemType><Furnace/></HeatingSystemType>
        <HeatingSystemFuel>natural gas</HeatingSystemFuel>
        <HeatingCapacity>36000.0</HeatingCapacity>
        <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
      </HeatingSystem>
    </HVACPlant>"#;
    let geometry = ducted_hpxml::DuctGeometry::first();
    let hvac = ducted_hpxml::hvac_body(
        FURNACE_PLANT,
        &geometry.hvac_distribution_xml(Some(0.10), Some(0.05)),
    );
    let hpxml = geometry.building_hpxml(&hvac).replace(
        "</Systems>",
        "<MechanicalVentilation><VentilationFans><VentilationFan>\
             <SystemIdentifier id=\"VentilationFan1\"/>\
             <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
             <FanType>exhaust only</FanType><RatedFlowRate>50</RatedFlowRate>\
             <FanPower>40</FanPower>\
             </VentilationFan></VentilationFans></MechanicalVentilation></Systems>",
    );
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, -5.0);
    let mut step_result = StepResult::default();
    step_n(
        &mut dwelling,
        &mut step_result,
        8,
        "dynamic furnace warm-in",
    );
    let equipment_names: Vec<String> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    assert!(
        equipment_names.iter().any(|name| name == "Gas Furnace"),
        "the synthetic dwelling must carry the furnace: {equipment_names:?}"
    );
    assert!(
        equipment_names
            .iter()
            .any(|name| name.contains("Ventilation")),
        "the synthetic dwelling must carry the ventilation fan: {equipment_names:?}"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    let mut active_furnace_steps = 0usize;
    let mut dynamic_duct_steps = 0usize;
    let mut preview_steps = 0usize;
    for step in 0..32 {
        dwelling.step_into(&mut step_result).unwrap_or_else(|err| {
            panic!("dynamic furnace/ventilation asserted step {step} must succeed: {err:?}")
        });
        if step_result.hvac_heating_w.abs() > 1e-6 {
            active_furnace_steps += 1;
        }
        let infiltration = hvac_assembled::hvac_telemetry(
            &dwelling,
            &EndUse::HVAC_HEATING,
            tk::DUCT_INFILTRATION_W,
        )
        .unwrap_or(0.0);
        if infiltration.abs() > 1e-9 {
            dynamic_duct_steps += 1;
        }
        let ventilation_flow = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().end_use == EndUse::VENTILATION)
            .and_then(|eq| eq.telemetry().get(tk::FAN_POWER_W))
            .unwrap_or(0.0);
        if ventilation_flow.abs() > 1e-9 {
            preview_steps += 1;
        }
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert!(active_furnace_steps > 0, "the window must run the furnace");
    assert!(
        dynamic_duct_steps > 0,
        "the window must run the dynamic duct model"
    );
    assert!(preview_steps > 0, "the window must run the ventilation fan");
    assert_eq!(
        after - before,
        0,
        "the dynamic furnace and ventilation preview step allocated {} times over 32 \
         steady-state steps",
        after - before,
    );
}

/// A dwelling carrying a live portable resistance heater running at rated
/// power steps allocation-free in steady state: the equipment's telemetry
/// caches and port accumulation allocate nothing per step.
#[test]
fn the_portable_heater_step_allocates_nothing_in_steady_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("portable-heater-alloc.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 9413, 12000, None);
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
    let mut spec =
        common::sample_equipment_spec("Portable Heater", "Portable Heater", serde_json::json!({}));
    spec.parameters
        .insert("initial_on".into(), serde_json::json!(true));
    spec.parameters
        .insert("rated_power_w".into(), serde_json::json!(1500.0));
    dwelling
        .add_equipment_spec(spec)
        .expect("portable heater adds");
    let mut step_result = StepResult::default();
    step_n(
        &mut dwelling,
        &mut step_result,
        5,
        "portable heater warm-in",
    );
    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Portable Heater")
        .expect("portable heater is live");
    assert!(
        heater
            .core_output()
            .flows
            .electric_w
            .is_some_and(|power| power.net_consumption_w() > 1400.0),
        "the asserted window must carry the heater running"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(
        &mut dwelling,
        &mut step_result,
        96,
        "portable heater asserted",
    );
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the portable heater step allocated {} times over the 96 asserted steps",
        after - before,
    );
}

/// A steady-state step carrying a sealed dynamic-duct heat pump, a Preserved
/// battery swap, and a live portable heater allocates nothing: every new hot
/// path runs together on the production step pipeline.
#[test]
fn the_sealed_dynamic_duct_preserved_battery_and_portable_heater_step_allocates_nothing_in_steady_state()
 {
    use hares_equipment::battery::Battery;
    use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig, StateTransferPolicy};
    use hares_types::{DuctDistributionMode, DuctSealingUpdate};

    let geometry = ducted_hpxml::DuctGeometry::first();
    let hpxml = ducted_hpxml::synthetic_hpxml(&geometry, ducted_hpxml::cold_snap_heat_pump_plant());
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, -30.0);

    let ducted = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == EndUse::HVAC_HEATING && eq.duct_distribution().is_some()
        })
        .expect("the synthetic heat pump exposes a duct distribution")
        .descriptor()
        .name
        .clone();
    dwelling
        .update_duct_sealing(
            &ducted,
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.02),
                return_leakage_frac: Some(0.01),
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the live duct sealing update applies");
    let readback = dwelling
        .duct_distribution(&ducted)
        .expect("duct read-back succeeds")
        .expect("the heat pump exposes a duct distribution");
    assert_eq!(readback.mode, DuctDistributionMode::Dynamic);

    let env = dwelling.latest_env().clone();
    let make_battery = |config: &BatteryConfig| {
        let config = EquipmentConfig::from_typed(
            "Allocation Battery".to_string(),
            "Battery".to_string(),
            config.clone(),
        )
        .expect("battery config");
        let mut battery = Battery::new(config.clone());
        battery.init(&config, &env).expect("battery init");
        battery
    };
    let donor = common::default_test_battery_config();
    dwelling
        .add_equipment(Box::new(make_battery(&donor)))
        .expect("the battery donor joins");
    let replacement = BatteryConfig {
        capacity_j: 15.0 * 3.6e6,
        ..common::default_test_battery_config()
    };
    dwelling
        .replace_equipment_with_options(
            "Allocation Battery",
            Box::new(make_battery(&replacement)),
            StateTransferPolicy::Preserve,
        )
        .expect("the battery Preserve swap succeeds");

    let mut spec =
        common::sample_equipment_spec("Portable Heater", "Portable Heater", serde_json::json!({}));
    spec.parameters
        .insert("initial_on".into(), serde_json::json!(true));
    spec.parameters
        .insert("rated_power_w".into(), serde_json::json!(1500.0));
    dwelling
        .add_equipment_spec(spec)
        .expect("portable heater adds");

    let mut step_result = StepResult::default();
    step_n(
        &mut dwelling,
        &mut step_result,
        8,
        "sealed duct, preserved battery, and portable heater warm-in",
    );
    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Portable Heater")
        .expect("portable heater is live");
    assert!(
        heater
            .core_output()
            .flows
            .electric_w
            .is_some_and(|power| power.net_consumption_w() > 1400.0),
        "the asserted window must carry the portable heater running"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    let mut active_duct_steps = 0usize;
    for step in 0..32 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("combined asserted step {step} must succeed: {err:?}"));
        if hvac_assembled::hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::DUCT_INFILTRATION_W)
            .unwrap_or(0.0)
            .abs()
            > 1e-9
        {
            active_duct_steps += 1;
        }
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert!(
        active_duct_steps > 0,
        "the asserted window must execute the sealed dynamic duct model"
    );
    assert_eq!(
        after - before,
        0,
        "the combined sealed-duct, preserved-battery, and portable-heater step allocated {} \
         times over 32 steady-state steps",
        after - before,
    );
}

/// The 60 s unified-control steady-state witness: a two-stage air-source heat
/// pump stepping at 60 s in a heating window and a cooling window allocates
/// nothing across the asserted window while the solver-driven control,
/// staging, and telemetry run every step.
#[test]
fn the_sixty_second_heat_pump_steps_allocate_nothing_in_steady_state() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(12000.0);
    for (season, outdoor_c, end_use) in [
        ("heating", 0.0_f64, EndUse::HVAC_HEATING),
        ("cooling", 40.0_f64, EndUse::HVAC_COOLING),
    ] {
        let (_dir, mut dwelling) =
            hvac_assembled::build_at(&hpxml, outdoor_c, chrono::Duration::seconds(60));
        let mut step_result = StepResult::default();
        step_n(
            &mut dwelling,
            &mut step_result,
            192,
            &format!("{season} 60 s warm-in"),
        );
        let before = thread_allocations().expect("the counting allocator is installed");
        let mut active_steps = 0usize;
        for step in 0..64 {
            dwelling.step_into(&mut step_result).unwrap_or_else(|err| {
                panic!("{season} 60 s asserted step {step} must succeed: {err:?}")
            });
            let delivered = if end_use == EndUse::HVAC_HEATING {
                step_result.hvac_heating_w
            } else {
                step_result.hvac_cooling_w
            };
            if delivered.abs() > 1e-6 {
                active_steps += 1;
            }
        }
        let after = thread_allocations().expect("the counting allocator is installed");
        assert!(
            active_steps > 0,
            "{season} 60 s: the asserted window must run the unit through the solver-driven path"
        );
        assert_eq!(
            after - before,
            0,
            "{season} 60 s: the unified-control step allocated {} times over 64 steady-state \
             steps; solver feedback, staging, and telemetry must stay allocation-free",
            after - before,
        );
    }
}

/// A conditioned-basement dwelling whose single Kiva ground domain couples
/// both the slab Floor face and the below-grade FoundationWall face. After a
/// warm-in, steady-state full-dwelling steps perform zero heap allocations,
/// proving the two-face ground coupling stays allocation-free in the hot loop.
#[test]
fn the_kiva_conditioned_basement_step_allocates_nothing_in_steady_state() {
    use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sim_config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: chrono::DateTime::parse_from_rfc3339("2019-01-15T00:00:00-07:00")
            .expect("start time"),
        duration: chrono::Duration::hours(48),
        time_res: chrono::Duration::seconds(900),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    };
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples/base.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the conditioned-basement dwelling builds");
    let domains = &dwelling.thermal_solver().config().ground_domains;
    assert_eq!(domains.len(), 1, "one connected basement foundation group");
    assert!(
        domains[0].domain.below_grade_depth_m > 0.0,
        "the basement domain carries the below-grade wall face"
    );
    assert!(dwelling.thermal_solver().ground_domain(0).is_some());

    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 32, "basement warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "basement asserted");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the Kiva two-face conditioned-basement step allocated {} times over 96 \
         steady-state steps",
        after - before
    );
    let state = dwelling
        .thermal_solver()
        .ground_domain(0)
        .expect("domain")
        .export_state();
    assert!(
        state.cell_temperatures_c.iter().all(|t| t.is_finite()),
        "the coupled soil state stays finite"
    );
}

/// The assembled multi-zone open-doorway dwelling's steady-state allocation
/// witness: two conditioned zones and one floating unconditioned indoor room
/// with a closed multi-layer partition, an open doorway, a Kiva 2D ground
/// domain, simultaneous per-zone ideal HVAC, metrics, and a memory report.
/// After first-step initialization, the full step path (thermal solver,
/// humidity solver, joint ideal-HVAC solve, recording, and metrics) allocates
/// nothing.
#[test]
fn the_multizone_open_doorway_step_allocates_nothing_in_steady_state() {
    let mut dwelling =
        multizone_fixture::multizone_dwelling(32, true, vec![multizone_fixture::frame_report(6)]);
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 1, "multizone warm-in");

    let mut active_doorway_steps = 0usize;
    for step in 0..31 {
        let before = thread_allocations().expect("the counting allocator is installed");
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("multizone asserted step {step} must succeed: {err:?}"));
        let after = thread_allocations().expect("the counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "multi-zone steady-state step {step} allocated {} times after first-step \
             initialization; thermal, humidity, simultaneous ideal HVAC, recording, and \
             metrics must stay allocation-free",
            after - before,
        );
        let doorway_active = dwelling
            .latest_env()
            .domains
            .thermal
            .get()
            .is_some_and(|update| {
                update
                    .interzone_exchanges
                    .iter()
                    .any(|exchange| exchange.mass_flow_kg_s > 0.0)
            });
        active_doorway_steps += usize::from(doorway_active);
        assert!(
            step_result.hvac_heating_w > 1e-6 && step_result.hvac_cooling_w > 1e-6,
            "step {step} must exercise simultaneous heating and cooling delivery: \
             heating={} W, cooling={} W",
            step_result.hvac_heating_w,
            step_result.hvac_cooling_w,
        );
    }
    assert_eq!(
        active_doorway_steps, 31,
        "the asserted window must carry live open-doorway mixing on every step"
    );
}

/// The multi-head HPXML fixture extended with a third conditioned zone and
/// third indoor head, so the three-head allocation gate exercises a real
/// production HPXML assembly with three active heads.
fn three_head_fixture_xml() -> String {
    let xml = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("the multi-head fixture reads");
    let xml = xml
        .replace(
            "<ConditionedFloorArea units=\"m2\">70</ConditionedFloorArea>",
            "<ConditionedFloorArea units=\"m2\">90</ConditionedFloorArea>",
        )
        .replace(
            "<ConditionedBuildingVolume units=\"m3\">175</ConditionedBuildingVolume>",
            "<ConditionedBuildingVolume units=\"m3\">225</ConditionedBuildingVolume>",
        );
    let zone_anchor = "        </Zone>\n      </Zones>";
    assert!(
        xml.contains(zone_anchor),
        "the fixture carries its zone list"
    );
    let study_zone = r#"        </Zone>
        <Zone>
          <SystemIdentifier id="study"/>
          <ZoneName>Study</ZoneName>
          <ZoneType>conditioned</ZoneType>
          <Spaces>
            <Space>
              <SystemIdentifier id="SpaceStudy"/>
              <SpaceName>Study</SpaceName>
              <FloorArea units="m2">20</FloorArea>
              <CeilingHeight units="m">2.5</CeilingHeight>
            </Space>
          </Spaces>
        </Zone>
      </Zones>"#;
    let xml = xml.replacen(zone_anchor, study_zone, 1);
    let wall_anchor = "          </Wall>\n        </Walls>";
    assert!(
        xml.contains(wall_anchor),
        "the fixture carries its wall list"
    );
    let study_wall = r#"          </Wall>
          <Wall>
            <SystemIdentifier id="WallStudy"/>
            <AttachedToSpace idref="SpaceStudy"/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">20</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>"#;
    let xml = xml.replacen(wall_anchor, study_wall, 1);
    let roof_anchor = "          </Roof>\n        </Roofs>";
    assert!(
        xml.contains(roof_anchor),
        "the fixture carries its roof list"
    );
    let study_roof = r#"          </Roof>
          <Roof>
            <SystemIdentifier id="RoofStudy"/>
            <AttachedToSpace idref="SpaceStudy"/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">20</Area>
            <Azimuth>180</Azimuth>
            <Pitch>4</Pitch>
          </Roof>
        </Roofs>"#;
    let xml = xml.replacen(roof_anchor, study_roof, 1);
    let floor_anchor = "          </Floor>\n        </Floors>";
    assert!(
        xml.contains(floor_anchor),
        "the fixture carries its floor list"
    );
    let study_floor = r#"          </Floor>
          <Floor>
            <SystemIdentifier id="FloorStudy"/>
            <AttachedToSpace idref="SpaceStudy"/>
            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>
            <Area units="m2">20</Area>
          </Floor>
        </Floors>"#;
    let xml = xml.replacen(floor_anchor, study_floor, 1);
    let head_anchor = "                </IndoorHeads>";
    assert!(
        xml.contains(head_anchor),
        "the fixture carries its indoor heads"
    );
    let study_head = r#"                  <IndoorHead>
                    <SystemIdentifier id="HeadStudy"/>
                    <AttachedToZone idref="study"/>
                    <CoolingCapacity units="Btu/hr">8000</CoolingCapacity>
                    <HeatingCapacity units="Btu/hr">8000</HeatingCapacity>
                    <RatedSHR>0.8</RatedSHR>
                    <FanPowerWatts>20</FanPowerWatts>
                    <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
                    <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                    <Priority>3</Priority>
                  </IndoorHead>
                </IndoorHeads>"#;
    let xml = xml.replacen(head_anchor, study_head, 1);
    let control_anchor = "          </HVACControl>\n        </HVAC>";
    assert!(
        xml.contains(control_anchor),
        "the fixture carries its controls"
    );
    let study_control = r#"          </HVACControl>
          <HVACControl>
            <SystemIdentifier id="ControlStudy"/>
            <AttachedToZone idref="study"/>
            <SetpointTempHeatingSeason>86</SetpointTempHeatingSeason>
            <SetpointTempCoolingSeason>95</SetpointTempCoolingSeason>
          </HVACControl>
        </HVAC>"#;
    xml.replacen(control_anchor, study_control, 1)
        .replace(
            "<SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            "<SetpointTempHeatingSeason>86</SetpointTempHeatingSeason>",
        )
        .replace(
            "<SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>",
            "<SetpointTempCoolingSeason>95</SetpointTempCoolingSeason>",
        )
}

fn three_head_manifest() -> String {
    r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = 30.0
cooling_setpoint_c = 35.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = 30.0
cooling_setpoint_c = 35.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
heating_setpoint_c = 30.0
cooling_setpoint_c = 35.0

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "bedroom"
share = 0.3

[[occupancy]]
zone_key = "study"
share = 0.2
"#
    .to_string()
}

fn three_head_multi_head_dwelling() -> Dwelling {
    let mut config = common::cz2a_config(16 * 60, 60, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(three_head_fixture_xml()));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        three_head_manifest(),
    )));
    config.settings.sim_config.metrics = true;
    config.settings.sim_config.reports = vec![ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Pattern("Multi*".to_string()),
        frequency: Frequency::default(),
        destination: Destination::Memory,
    }];
    Dwelling::from_config(config).expect("three-head multi-head dwelling builds")
}

/// The three-head multi-head mini-split steady state: the first step pays
/// the one-time setup (telemetry schema registration, recorder first-row
/// capacity, and metric plan allocation), then every subsequent full dwelling
/// step - including all three heads' control, ideal-capacity dispatch,
/// composite physics, per-zone recording columns, and metrics accumulation -
/// allocates nothing in both debug and release profiles.
#[test]
fn the_three_head_multi_head_step_allocates_nothing_after_step_one() {
    let mut dwelling = three_head_multi_head_dwelling();
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 1, "three-head first step");

    let mut active_heating_steps = 0usize;
    let mut all_heads_active = false;
    for step in 1..16 {
        let before = thread_allocations().expect("the counting allocator is installed");
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("three-head asserted step {step} must succeed: {err:?}"));
        let after = thread_allocations().expect("the counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "three-head multi-head steady-state step {step} allocated {} times after step 1; \
             control, ideal-capacity dispatch, composite physics, per-zone recording, and \
             metrics must stay allocation-free",
            after - before,
        );
        let composite = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
            .expect("the composite is on the roster");
        let hares_equipment::EquipmentZoneBindings::Many(zones) = composite.zone_bindings() else {
            panic!("the composite binds multiple zones");
        };
        let heated_heads = zones
            .iter()
            .filter(|zone| composite.per_zone_thermal_output_w(**zone).unwrap_or(0.0) > 1.0)
            .count();
        active_heating_steps += usize::from(heated_heads > 0);
        all_heads_active |= heated_heads == zones.len();
    }
    assert!(
        active_heating_steps > 0,
        "at least one asserted step must exercise active multi-head delivery"
    );
    assert!(
        all_heads_active,
        "at least one asserted step must drive all three heads at once"
    );
    let result = dwelling.finish().expect("the three-head run finishes");
    assert_eq!(result.reports.len(), 1, "the memory report finishes");
    assert_eq!(
        result.reports[0].rows, 16,
        "the report records all 16 steps"
    );
    let schema = result.reports[0].batches()[0].schema();
    let per_zone_electric_columns = schema
        .fields()
        .iter()
        .filter(|field| {
            field
                .name()
                .starts_with("Multi-Head HVAC Electric Power - ")
        })
        .count();
    assert_eq!(
        per_zone_electric_columns, 3,
        "the report records the three heads' per-zone electric columns"
    );
    let metrics = result.metrics.as_ref().expect("metrics were requested");
    assert_eq!(
        metrics.zone_metrics.len(),
        3,
        "three per-zone metric entries"
    );
    for zone in metrics.zone_metrics.values() {
        assert!(zone.hvac_electric_kwh.unwrap() > 0.0);
    }
}

/// Exact allocation counts for a live ventilation roster mutation: the
/// rebuilt solver zone-flow map, the roster name/id/dispatch maps, the
/// rebuilt catalogue (including its declared-end-use metadata view), the
/// rebuilt per-equipment step scope/validation caches, and the output cache
/// planning. The live update moves its declaration in place and applies it by
/// reference, so no extra roster map clone is part of the count. Debug builds
/// also run the project's `debug_assertions`-gated checks, which account for
/// the small debug/release delta.
#[cfg(debug_assertions)]
const LIVE_VENTILATION_REMOVE_EQUIPMENT_ALLOCATIONS: u64 = 7309;
#[cfg(not(debug_assertions))]
const LIVE_VENTILATION_REMOVE_EQUIPMENT_ALLOCATIONS: u64 = 6961;
#[cfg(debug_assertions)]
const LIVE_VENTILATION_REPLACE_EQUIPMENT_ALLOCATIONS: u64 = 7517;
#[cfg(not(debug_assertions))]
const LIVE_VENTILATION_REPLACE_EQUIPMENT_ALLOCATIONS: u64 = 7157;

#[test]
fn the_first_step_after_a_live_ventilation_roster_change_allocates_nothing() {
    // Verbosity 0 keeps the report active without the removed fan's
    // per-equipment columns, whose first null would materialise a validity
    // bitmap unrelated to the solver scratch this test pins.
    let mut dwelling =
        multizone_fixture::multizone_dwelling(32, true, vec![multizone_fixture::frame_report(0)]);
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 2, "multizone warm-in");

    let before = thread_allocations().expect("the counting allocator is installed");
    dwelling
        .step_into(&mut step_result)
        .expect("steady-state precondition step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "precondition: steady-state multi-zone step is allocation-free"
    );

    let name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.ventilation_roster_physics().is_some())
        .map(|eq| eq.descriptor().name.clone())
        .expect("the fixture carries a ventilation fan");
    let before = thread_allocations().expect("the counting allocator is installed");
    let removed = dwelling.remove_equipment(&name).expect("fan removes");
    let after = thread_allocations().expect("the counting allocator is installed");
    let mutation_allocations = after - before;
    drop(removed);
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.ventilation_roster_physics().is_some()),
        "precondition: the ventilation fan was removed from the live roster"
    );
    assert!(
        !dwelling.thermal_solver().config().ventilation.balanced,
        "precondition: removing the last fan restores the unbalanced no-fan baseline flag"
    );
    assert_eq!(
        mutation_allocations, LIVE_VENTILATION_REMOVE_EQUIPMENT_ALLOCATIONS,
        "remove_equipment allocated {mutation_allocations} times; expected the pinned exact count"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    dwelling
        .step_into(&mut step_result)
        .expect("first post-roster-change step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the first step after a live ventilation roster change allocated {} times; \
         a live roster update must preserve the solver's retained scratch capacity",
        after - before,
    );
}

#[test]
fn the_first_step_after_a_ventilation_recovery_change_allocates_nothing() {
    let mut dwelling =
        multizone_fixture::multizone_dwelling(32, true, vec![multizone_fixture::frame_report(0)]);
    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 2, "multizone warm-in");

    let before = thread_allocations().expect("the counting allocator is installed");
    dwelling
        .step_into(&mut step_result)
        .expect("steady-state precondition step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(after - before, 0, "steady-state precondition");

    let name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.ventilation_roster_physics().is_some())
        .map(|eq| eq.descriptor().name.clone())
        .expect("the fixture carries a ventilation fan");
    let replacement = multizone_fixture::live_ventilation_fan(
        &dwelling,
        &name,
        hares_types::ZoneId(1),
        "hrv",
        Some(0.75),
    );
    let before = thread_allocations().expect("the counting allocator is installed");
    let evicted = dwelling
        .replace_equipment(&name, replacement)
        .expect("the exhaust fan becomes an HRV");
    let after = thread_allocations().expect("the counting allocator is installed");
    let mutation_allocations = after - before;
    drop(evicted);
    assert!(
        dwelling.thermal_solver().config().ventilation.balanced
            && dwelling
                .thermal_solver()
                .config()
                .ventilation
                .sensible_recovery_efficiency
                == 0.75,
        "the measured step must exercise changed recovery physics"
    );
    assert_eq!(
        mutation_allocations, LIVE_VENTILATION_REPLACE_EQUIPMENT_ALLOCATIONS,
        "replace_equipment allocated {mutation_allocations} times; expected the pinned exact count"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    dwelling
        .step_into(&mut step_result)
        .expect("first post-recovery-change step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the first step after a non-empty roster update allocated {} times; changed recovery \
         physics must reuse the retained solver scratch",
        after - before,
    );
}

#[test]
fn the_first_step_after_a_multizone_checkpoint_restore_allocates_nothing() {
    let mut source =
        multizone_fixture::multizone_dwelling(32, true, vec![multizone_fixture::frame_report(0)]);
    let mut step_result = StepResult::default();
    step_n(&mut source, &mut step_result, 3, "multizone restore source");
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");

    // This warmed-target window pins the steady-state load_checkpoint path.
    // The fresh-target tests below pin the cold solver restore scratch without
    // warming away construction-time capacity resets.
    let mut restored =
        multizone_fixture::multizone_dwelling(32, true, vec![multizone_fixture::frame_report(0)]);
    step_n(
        &mut restored,
        &mut step_result,
        3,
        "multizone restore target warm-in",
    );
    restored
        .load_checkpoint(checkpoint)
        .expect("multizone checkpoint restores");

    let before = thread_allocations().expect("the counting allocator is installed");
    restored
        .step_into(&mut step_result)
        .expect("first post-restore step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the first step after a multi-zone checkpoint restore allocated {} times; \
         restore must rehydrate the solver's retained scratch capacity",
        after - before,
    );
}

#[test]
fn fresh_solver_restore_allocates_nothing_on_first_prepare_and_resolve() {
    use hares_types::{DomainSolver, DomainUpdate, InterzoneExchange, THERMAL};
    let mut source = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    let mut step_result = StepResult::default();
    step_n(&mut source, &mut step_result, 3, "multizone restore source");
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");
    let target = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    let env = target.latest_env().clone();

    let mut solver = target.thermal_solver().clone();
    solver
        .restore_state(&checkpoint.thermal)
        .expect("fresh solver thermal state restores");
    let before = thread_allocations().expect("the counting allocator is installed");
    solver
        .prepare_inputs(&hares_types::PortSlots::default(), &env)
        .expect("fresh restored solver's first prepare succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "a fresh restored solver's first prepare allocated {} times; restore must rehydrate          every construction-reserved scratch, backup, and cache capacity",
        after - before,
    );

    let mut solver = target.thermal_solver().clone();
    solver
        .restore_state(&checkpoint.thermal)
        .expect("fresh solver thermal state restores");
    let n_zones = env.zones.len();
    let mut out = DomainUpdate::empty(THERMAL);
    out.zone_temperatures_c = Vec::with_capacity(n_zones);
    out.custom_payload = Some(Vec::with_capacity(n_zones * 5));
    out.interzone_exchanges = (0..solver.config().doorways.len())
        .map(|_| InterzoneExchange {
            connection_id: String::with_capacity(64),
            from_zone: hares_types::ZoneId(0),
            to_zone: hares_types::ZoneId(0),
            open_fraction: 0.0,
            volume_flow_m3_s: 0.0,
            mass_flow_kg_s: 0.0,
            sensible_w: 0.0,
            moisture_mass_flow_kg_s: None,
        })
        .collect();
    let dt = std::time::Duration::from_secs_f64(env.time_step_secs());
    let before = thread_allocations().expect("the counting allocator is installed");
    solver
        .resolve(&hares_types::PortSlots::default(), &env, dt, &mut out)
        .expect("fresh restored solver's first full step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "a fresh restored solver's first full step allocated {} times; prepare, integrate,          and environment-cache adoption must reuse rehydrated scratch capacities",
        after - before,
    );
}

#[test]
fn fresh_restore_rehydrates_secondary_zone_roster_scratch() {
    use hares_types::PortSlots;

    let fresh_config = || {
        let mut config = multizone_fixture::multizone_config(32, false, Vec::new());
        let InputSource::Text(xml) = &config.hpxml else {
            panic!("the multi-zone fixture carries text HPXML");
        };
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
            "</VentilationFan>",
            r#"</VentilationFan><VentilationFan>
                  <SystemIdentifier id='SecondVentilationFan'/>
                  <FanType>exhaust only</FanType>
                  <RatedFlowRate>30.0</RatedFlowRate>
                  <HoursInOperation>24.0</HoursInOperation>
                  <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                  <AttachedToZone idref="sunroom"/>
                  <FanPower>10.0</FanPower>
                </VentilationFan>"#,
        )));
        config
    };
    let mut donor = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    let mut step_result = StepResult::default();
    step_n(
        &mut donor,
        &mut step_result,
        3,
        "secondary-roster restore donor",
    );
    let checkpoint = donor.save_checkpoint().expect("checkpoint saves");
    let target = Dwelling::from_config(fresh_config()).expect("fresh target builds");
    let fresh_roster = hares_envelope::VentilationRosterUpdate::from_solver_config(
        target.thermal_solver().config(),
    );
    assert!(
        fresh_roster.zone_flows_m3_s.len() > checkpoint.thermal.zone_ventilation_flow_m3_s.len(),
        "the fresh target carries a secondary-zone flow the donor lacks"
    );
    let env = target.latest_env().clone();
    let mut solver = target.thermal_solver().clone();
    solver
        .restore_state(&checkpoint.thermal)
        .expect("donor thermal state restores");
    solver
        .apply_ventilation_roster(fresh_roster)
        .expect("fresh secondary-zone roster applies");

    let before = thread_allocations().expect("the counting allocator is installed");
    solver
        .prepare_inputs(&PortSlots::default(), &env)
        .expect("first prepare with the fresh secondary roster succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "restoring the donor before applying the fresh secondary roster allocated {} times; \
         the final roster, not the donor's smaller roster, must size the airflow cache",
        after - before,
    );
}

#[test]
fn fresh_target_first_step_after_building_restore_adds_no_allocations() {
    let mut step_result = StepResult::default();
    let mut baseline = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    let before = thread_allocations().expect("the counting allocator is installed");
    baseline
        .step_into(&mut step_result)
        .expect("fresh baseline step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    let fresh_first_step = after - before;

    let mut source = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    step_n(&mut source, &mut step_result, 3, "multizone restore source");
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");

    let mut restored = multizone_fixture::multizone_dwelling(32, false, Vec::new());
    restored
        .restore_building_state(&checkpoint)
        .expect("multizone building state restores");
    let before = thread_allocations().expect("the counting allocator is installed");
    restored
        .step_into(&mut step_result)
        .expect("first post-restore step succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    let restored_first_step = after - before;
    assert!(
        restored_first_step <= fresh_first_step,
        "a fresh restore target's first step allocated {restored_first_step} times; an \
         un-restored fresh dwelling's first step already pays {fresh_first_step} unrelated \
         component first-step allocations, so restore must add none (fresh solver prepare and \
         full-step scratch are pinned separately)"
    );
}

#[test]
fn synthetic_flow_schedule_with_defrost_varying_hrv_allocates_nothing_in_steady_state() {
    use hares_equipment::config::ConfigPayload;
    use hares_equipment::ventilation::Ventilation;
    use hares_equipment::{Equipment, EquipmentConfig};

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let epw = root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
    let schedule = (0..24)
        .map(|h| if h < 12 { "0.05" } else { "0.08" })
        .collect::<Vec<_>>()
        .join(", ");
    let toml = format!(
        r#"building_id = 650

[simulation]
start_time = "2023-01-15T00:00:00-07:00"
time_res = 900
duration = 86400
output_chunk_size = 1000
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "none"

[weather]
epw_path = "{}"

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0

[ventilation]
flow_schedule_m3_s = [{schedule}]
"#,
        epw.to_str().expect("utf8 path")
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("hrv_flow_schedule.toml");
    std::fs::write(&path, toml).expect("write synthetic toml");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("dwelling builds");

    let data = serde_json::json!({
        "zone_id": 1,
        "flow_rate_m3_s": 0.035,
        "fan_power_w": 50.0,
        "ventilation_type": "hrv",
        "balanced": true,
        "sensible_effectiveness": 0.70,
        "latent_effectiveness": 0.0,
        "defrost_temp_c": 12.0
    });
    let config = EquipmentConfig::with_payload(
        "HRV Fan".to_string(),
        "HRV Fan".to_string(),
        ConfigPayload::Typed {
            type_name: "Ventilation".to_string(),
            version: 1,
            data,
        },
    );
    let env = dwelling.latest_env().clone();
    let mut fan = Ventilation::new(config.clone());
    fan.init(&config, &env).expect("fan init");
    dwelling.add_equipment(Box::new(fan)).expect("add fan");

    let mut result = StepResult::default();
    step_n(&mut dwelling, &mut result, 2, "hrv flow-schedule warm-in");

    let before = thread_allocations().expect("counting allocator");
    step_n(&mut dwelling, &mut result, 24, "hrv flow-schedule asserted");
    let allocations = thread_allocations().expect("counting allocator") - before;
    assert_eq!(
        allocations, 0,
        "scheduled-flow dwelling with defrost-varying HRV must allocate nothing in steady state; \
         allocated {allocations} times over 24 steps"
    );
}

/// A file-free external-weather dwelling stepped through the one-shot
/// `step_into_with_weather` path allocates nothing in steady state.
#[test]
fn the_external_weather_step_allocates_nothing_in_steady_state() {
    use hares_input::{
        AnnualClimateSummary, DefaultsSource, ExternalWeatherConfig, InputSource, SimulationConfig,
        SiteLocationOverride, WeatherInput, WeatherTick,
    };

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let weather_path = root.join("data/examples/USA_CO_Denver.epw");
    let building =
        hares_input::parse_hpxml(&fixture.join("building.xml")).expect("the fixture HPXML parses");
    let weather = hares_input::parse_weather(&weather_path).expect("the fixture EPW parses");
    let site = hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &SiteLocationOverride::default(),
    );
    let start =
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("start time");
    let sim_config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::Off,
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start,
        duration: chrono::Duration::hours(16),
        time_res: chrono::Duration::seconds(900),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::Hour24,
        weather_year: hares_input::WeatherYear::Typical,
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    };
    let external = ExternalWeatherConfig::new(site, AnnualClimateSummary::new(10.0, 12.0, 3.0));
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::External(external),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the external dwelling builds");
    let mut step_result = StepResult::default();
    for step in 0..32usize {
        let ts = start.timestamp() + i64::try_from(step).expect("step fits") * 900;
        let tick = WeatherTick::new(ts, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
        dwelling
            .step_into_with_weather(Some(tick), &mut step_result)
            .unwrap_or_else(|err| panic!("external warm-in step {step} must succeed: {err:?}"));
    }
    let before = thread_allocations().expect("the counting allocator is installed");
    for step in 32..64usize {
        let ts = start.timestamp() + i64::try_from(step).expect("step fits") * 900;
        let tick = WeatherTick::new(ts, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
        dwelling
            .step_into_with_weather(Some(tick), &mut step_result)
            .unwrap_or_else(|err| panic!("external asserted step {step} must succeed: {err:?}"));
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the external-weather step allocated {} times over 32 steady-state steps",
        after - before,
    );
}

/// A natural-ventilation dwelling stepping through the lightweight preview
/// path allocates nothing in steady state, whether the HVAC call closes the
/// windows or leaves them open.
#[test]
fn natural_ventilation_preview_step_allocates_nothing_in_steady_state() {
    for (heating_c, label) in [(38.0, "calling"), (5.0, "idle")] {
        let mut dwelling = common::synthetic_natural_ventilation_dwelling(
            heating_c,
            39.0,
            0.0,
            "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
        );
        let mut result = StepResult::default();
        step_n(&mut dwelling, &mut result, 4, label);
        let before = thread_allocations().expect("the counting allocator is installed");
        step_n(&mut dwelling, &mut result, 24, label);
        let after = thread_allocations().expect("the counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "{label} natural-ventilation preview step allocated {} times over 24 steady-state steps",
            after - before,
        );
    }
}

/// The Fast profile's whole step allocates nothing in steady state either:
/// after the one-day warm-in, 96 steps between the two counter reads are
/// zero, proving the profile's construction trimming leaves no hidden
/// per-step exact scratch or heap traffic.
#[test]
fn fast_profile_whole_step_allocates_nothing_in_steady_state() {
    let config = window_config_with_profile(
        "cz6b_pv_battery_ev",
        None,
        None,
        192,
        Vec::new(),
        None,
        hares_input::PhysicsProfile::Fast,
    );
    let mut dwelling = Dwelling::from_config(config).expect("the Fast dwelling builds");
    assert_eq!(
        dwelling.resolved_model().physics.profile,
        hares_core::ResolvedPhysicsProfile::Fast,
        "the fixture must run the Fast profile"
    );
    assert!(
        !dwelling
            .thermal_solver()
            .config()
            .has_nonlinear_interior_exchange(),
        "the Fast fixture must carry no exact interior-exchange metadata"
    );

    let mut step_result = StepResult::default();
    step_n(&mut dwelling, &mut step_result, 96, "Fast warm-in");
    let before = thread_allocations().expect("the counting allocator is installed");
    step_n(&mut dwelling, &mut step_result, 96, "Fast asserted");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the Fast whole step allocated {} times over the 96 steps after the \
         warm-in; the profile's steady state must allocate nothing",
        after - before,
    );
}
