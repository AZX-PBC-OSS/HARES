//! The `SteppableFleet::from_configs` failure contract.
//!
//! When every config fails construction, the returned
//! `FleetError::AllSteppableDwellingsFailed` must carry each dwelling's
//! cause in its `causes` field, prefixed by the dwelling's `bldg_id`, so a
//! fleet error alone is diagnosable. When one dwelling builds, the error is
//! not returned: the surviving `build_errors` vec carries the broken
//! dwelling's cause and the healthy dwelling joins the fleet.
//!
//! Both cases break construction through the missing-schedule pattern: a
//! config whose `schedule_path` names a nonexistent file. A set schedule
//! path that cannot be read is a construction error naming the path, so the
//! per-dwelling cause can be pinned to it.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{DwellingConfig, SimulationConfig};
use hares_fleet::SteppableFleet;
use hares_fleet::fleet::FleetError;

/// One thread count's build outcome: surviving homes' building ids in input
/// order and `(bldg_id, message)` errors in the serial build's error order.
type FleetBuildOutcome = (Vec<i64>, Vec<(i64, String)>);

/// One fleet build's outcome at a thread count: surviving ids in input order
/// and errors in the serial construction-plus-timing-filter order.
fn build_outcome(configs: Vec<DwellingConfig>, n_threads: usize) -> FleetBuildOutcome {
    let (fleet, build_errors) =
        SteppableFleet::from_configs(configs, n_threads).expect("at least one dwelling builds");
    let ids = (0..fleet.len())
        .map(|index| fleet.bldg_id(index).expect("index is in range"))
        .collect();
    let errors = build_errors
        .into_iter()
        .map(|err| (err.bldg_id, err.message))
        .collect();
    (ids, errors)
}

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A config over the committed fixtures whose only variable is the schedule
/// source. `Some(path)` names the schedule file to read; `None` requests the
/// generated schedule from the shipped defaults directory. The HPXML and
/// weather stay valid either way, so a config that fails does so at the
/// schedule read and the error names its path.
fn config_with_schedule_source(bldg_id: i64, schedule_path: Option<PathBuf>) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 1, 15, 0, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: schedule_path.map(InputSource::Path),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration: Duration::hours(24),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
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
            },
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    }
}

/// When both dwellings fail construction, the error's display names the
/// failure count and both per-dwelling causes, and the variant's `causes`
/// field carries each dwelling's cause naming its own missing schedule path.
#[test]
fn all_failed_error_carries_each_dwelling_cause() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing_1 = dir.path().join("no-such-schedule-1.csv");
    let missing_2 = dir.path().join("no-such-schedule-2.csv");

    let configs = vec![
        config_with_schedule_source(1, Some(missing_1.clone())),
        config_with_schedule_source(2, Some(missing_2.clone())),
    ];

    let err = match SteppableFleet::from_configs(configs, 0) {
        Err(err @ FleetError::AllSteppableDwellingsFailed { .. }) => err,
        Err(other) => panic!("expected AllSteppableDwellingsFailed, got {other:?}"),
        Ok(_) => panic!("a fleet whose every dwelling fails construction must return an error"),
    };

    let message = err.to_string();
    assert!(
        message.contains("all dwellings failed to initialize (2 failure(s))"),
        "the error must name the failure count, got: {message}"
    );
    assert!(
        message.contains("dwelling 1:"),
        "the error must carry dwelling 1's cause, got: {message}"
    );
    assert!(
        message.contains("dwelling 2:"),
        "the error must carry dwelling 2's cause, got: {message}"
    );

    match err {
        FleetError::AllSteppableDwellingsFailed { count, causes } => {
            assert_eq!(count, 2, "one cause per failed dwelling");
            assert_eq!(causes.len(), 2, "the causes vec mirrors the count");
            assert!(
                causes[0].starts_with("dwelling 1:")
                    && causes[0].contains(&missing_1.display().to_string()),
                "dwelling 1's cause must name its missing schedule path, got: {}",
                causes[0]
            );
            assert!(
                causes[1].starts_with("dwelling 2:")
                    && causes[1].contains(&missing_2.display().to_string()),
                "dwelling 2's cause must name its missing schedule path, got: {}",
                causes[1]
            );
            assert!(
                message.contains(&causes[0]) && message.contains(&causes[1]),
                "the display must include both causes, got: {message}"
            );
        }
        other => panic!("expected AllSteppableDwellingsFailed, got {other:?}"),
    }
}

/// A directly constructed Rust config reaches the fleet through the
/// pre-parsed blueprint builder. Its declarative grid service must still be
/// validated: an invalid home fails construction instead of running with a
/// baseline the schema forbids, while a healthy home still joins the fleet.
#[test]
fn invalid_declared_grid_service_fails_only_that_dwelling() {
    let mut invalid = config_with_schedule_source(7, None);
    invalid.settings.sim_config.grid.voltage_pu = 0.4;
    let healthy = config_with_schedule_source(8, None);

    let (fleet, build_errors) = SteppableFleet::from_configs(vec![invalid, healthy], 0)
        .expect("the healthy dwelling still builds");

    assert_eq!(fleet.len(), 1);
    assert_eq!(fleet.bldg_id(0), Some(8));
    assert_eq!(build_errors.len(), 1);
    assert_eq!(build_errors[0].bldg_id, 7);
    assert!(
        build_errors[0].message.contains("voltage_pu")
            && build_errors[0].message.contains("[0.5, 1.5]"),
        "the construction error names the rejected grid baseline: {}",
        build_errors[0].message
    );
}

/// The all-failed error is the same at every thread count: parallel
/// construction must partition the failed dwellings back into input order,
/// so the `causes` vec and its count are bitwise the serial build's.
#[test]
fn all_failed_causes_are_identical_across_thread_counts() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing =
        ["a", "b", "c"].map(|suffix| dir.path().join(format!("no-such-schedule-{suffix}.csv")));

    let configs = || {
        vec![
            config_with_schedule_source(11, Some(missing[0].clone())),
            config_with_schedule_source(12, Some(missing[1].clone())),
            config_with_schedule_source(13, Some(missing[2].clone())),
        ]
    };

    let outcomes: Vec<(usize, Vec<String>)> = [0usize, 1, 2]
        .into_iter()
        .map(
            |n_threads| match SteppableFleet::from_configs(configs(), n_threads) {
                Err(FleetError::AllSteppableDwellingsFailed { count, causes }) => (count, causes),
                other => panic!(
                    "n_threads={n_threads}: every dwelling fails, so the fleet must \
                     return AllSteppableDwellingsFailed, got {other:?}"
                ),
            },
        )
        .collect();

    assert_eq!(outcomes[0].0, 3, "one cause per failed dwelling");
    assert!(outcomes[0].1[0].starts_with("dwelling 11:"));
    assert!(outcomes[0].1[1].starts_with("dwelling 12:"));
    assert!(outcomes[0].1[2].starts_with("dwelling 13:"));
    for (n_threads, outcome) in [0usize, 1, 2].into_iter().zip(&outcomes) {
        assert_eq!(
            outcome, &outcomes[0],
            "n_threads={n_threads} must carry the same causes in the same order as \
             the serial build"
        );
    }
}

/// A partial failure at every thread count keeps the same surviving dwelling
/// order and the same build-error order: the parallel build's indexed
/// partition rebuilds both vectors in input order.
#[test]
fn partial_failure_order_is_identical_across_thread_counts() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing =
        ["a", "b"].map(|suffix| dir.path().join(format!("no-such-schedule-{suffix}.csv")));

    let configs = || {
        vec![
            config_with_schedule_source(21, None),
            config_with_schedule_source(22, Some(missing[0].clone())),
            config_with_schedule_source(23, None),
            config_with_schedule_source(24, Some(missing[1].clone())),
            config_with_schedule_source(25, None),
        ]
    };

    let outcomes: Vec<FleetBuildOutcome> = [0usize, 1, 2]
        .into_iter()
        .map(|n_threads| build_outcome(configs(), n_threads))
        .collect();

    assert_eq!(
        outcomes[0].0,
        vec![21, 23, 25],
        "surviving dwellings keep input order"
    );
    assert_eq!(
        outcomes[0]
            .1
            .iter()
            .map(|(bldg_id, _)| *bldg_id)
            .collect::<Vec<_>>(),
        vec![22, 24],
        "build errors keep input order"
    );
    for (n_threads, outcome) in [0usize, 1, 2].into_iter().zip(&outcomes) {
        assert_eq!(
            outcome, &outcomes[0],
            "n_threads={n_threads} must match the serial build's order and messages"
        );
    }
}

/// A dwelling whose timing grid differs from dwelling 0 is filtered out after
/// construction at every thread count. With a construction failure beside it,
/// the serial filter appends the timing error after the construction error
/// identically at every thread count.
#[test]
fn timing_mismatch_filtering_is_identical_across_thread_counts() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing = dir.path().join("no-such-schedule.csv");
    let configs = || {
        let first = config_with_schedule_source(31, None);
        let mut second = config_with_schedule_source(32, None);
        second.settings.sim_config.duration = Duration::hours(12);
        vec![
            first,
            second,
            config_with_schedule_source(33, Some(missing.clone())),
        ]
    };

    let outcomes: Vec<FleetBuildOutcome> = [0usize, 1, 2]
        .into_iter()
        .map(|n_threads| build_outcome(configs(), n_threads))
        .collect();

    assert_eq!(outcomes[0].0, vec![31], "the matching home survives");
    assert_eq!(
        outcomes[0].1.len(),
        2,
        "construction and timing failures each carry a build error"
    );
    assert_eq!(outcomes[0].1[0].0, 33);
    assert!(
        outcomes[0].1[0].1.contains(&missing.display().to_string()),
        "the construction error comes first and names its missing schedule, got: {}",
        outcomes[0].1[0].1
    );
    assert_eq!(outcomes[0].1[1].0, 32);
    assert!(
        outcomes[0].1[1].1.contains("differs from dwelling 0"),
        "the timing-filter error follows and names the timing difference, got: {}",
        outcomes[0].1[1].1
    );
    for (n_threads, outcome) in [0usize, 1, 2].into_iter().zip(&outcomes) {
        assert_eq!(
            outcome, &outcomes[0],
            "n_threads={n_threads} must filter the mismatched home identically"
        );
    }
}

/// When one dwelling builds, the error is not returned: the fleet holds the
/// healthy dwelling and the `build_errors` vec carries the broken dwelling's
/// cause naming its missing schedule path.
#[test]
fn partially_failed_fleet_carries_the_broken_dwelling_cause_in_build_errors() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let missing = dir.path().join("no-such-schedule.csv");

    let configs = vec![
        config_with_schedule_source(1, None),
        config_with_schedule_source(2, Some(missing.clone())),
    ];

    let (fleet, build_errors) = match SteppableFleet::from_configs(configs, 0) {
        Ok((fleet, build_errors)) => (fleet, build_errors),
        Err(err) => {
            panic!("a fleet with one healthy dwelling must not return an error, got: {err}")
        }
    };

    assert_eq!(build_errors.len(), 1, "only the broken dwelling failed");
    assert_eq!(build_errors[0].bldg_id, 2);
    assert!(
        build_errors[0]
            .message
            .contains(&missing.display().to_string()),
        "the build error must name the broken dwelling's schedule path, got: {}",
        build_errors[0].message
    );
    assert_eq!(fleet.len(), 1, "the healthy dwelling joined the fleet");
    assert_eq!(
        fleet.bldg_id(0),
        Some(1),
        "the fleet holds the healthy dwelling"
    );
}
