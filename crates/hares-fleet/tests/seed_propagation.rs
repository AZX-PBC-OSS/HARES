//! The fleet's master-seed propagation: a home's stochastic streams under
//! the fleet are the streams the same home runs standalone with the same
//! master seed and building id, bitwise.
//!
//! The seeding contract: every home's streams derive from the master seed
//! and the home's own building id (`hares_types::rng::dwelling_seed`), so
//! the fleet's parallel stepping must not re-seed, share or advance any
//! home's streams differently than a standalone build does. Stepping parity
//! uses the EV-charging parity home (an EV driver actor and event-load
//! equipment: every seeded component class), two homes of it, and compares
//! the fleet's per-step series bitwise against two standalone runs. Streaming
//! `Fleet::simulate` parity uses a ResStock event-load home and compares its
//! hourly power against the standalone series.
//!
//! Two seeds under one master seed must also come out different: the
//! building id mixes the derivation, so two homes that differ in nothing
//! else draw different streams.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use arrow::array::{Array, Float64Array};
use chrono::{DateTime, Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, FORCING_COMPUTATIONS};
use hares_fleet::{Fleet, FleetReport, SteppableFleet};

/// The forcing counters are process-global, so every test in this binary that
/// builds dwellings serialises: a counter delta is then not perturbed by a
/// sibling test's construction under `cargo test`. nextest runs each test in
/// its own process, where the lock is uncontended.
static BUILD_EXCLUSIVITY: Mutex<()> = Mutex::new(());

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz5a_config(master_seed: u64, bldg_id: i64) -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz5a_ev_charging");
    DwellingConfig {
        hpxml: hares_input::InputSource::Path(fixture.join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(fixture.join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.epw"),
        ),
        defaults: hares_input::DefaultsSource::directory(
            project_root().join("python/hares/defaults"),
        ),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
                    .expect("valid start time"),
                duration: Duration::seconds(2 * 86_400),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                max_memory_rows: None,
                setpoint_deadband_c: None,
                master_seed,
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

/// A config whose site's UTC offset resolves through the coordinate lookup:
/// the OCHRE base fixture declares coordinates but no `Site/TimeZone/UTCOffset`,
/// and the ResStock CSV weather carries no embedded location, so the shared
/// `tzf-rs` finder supplies the offset (America/Denver, MST). The start is the
/// resolved offset's Jan 1 2018 midnight, the CSV's own actual year.
fn coordinate_lookup_config(bldg_id: i64) -> DwellingConfig {
    let root = project_root();
    let mut config = DwellingConfig {
        hpxml: hares_input::InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(hares_input::InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(
            root.join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"),
        ),
        defaults: hares_input::DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: DateTime::parse_from_rfc3339("2018-01-01T00:00:00-07:00")
                    .expect("valid start time"),
                duration: Duration::seconds(86_400),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                max_memory_rows: None,
                setpoint_deadband_c: None,
                master_seed: 42,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::Actual,
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    };
    // The start's offset is the site's resolved offset, the way the fleet's
    // own construction aligns a home's clock with its resolved site.
    let offset = hares_core::dwelling::site_offset(&config).expect("the site offset resolves");
    config.settings.sim_config.start_time = offset
        .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
        .single()
        .expect("Jan 1 midnight is a valid local start");
    config
}

/// A standalone dwelling's per-step series over its full horizon: the net
/// electric power and the telemetry's per-equipment power and SOC
/// channels, bitwise per step.
fn standalone_series(config: DwellingConfig) -> Vec<Vec<u64>> {
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let mut bits = Vec::new();
    for _ in 0..dwelling.clock.total_steps() {
        let step = dwelling.step().expect("the step runs");
        let telem = dwelling.telemetry().expect("telemetry");
        let mut step_bits = vec![step.net_electric_power_w.to_bits()];
        for p in &telem.equipment_power_w {
            step_bits.push(p.to_bits());
        }
        for s in &telem.equipment_soc {
            step_bits.push(s.to_bits());
        }
        bits.push(step_bits);
    }
    bits
}

/// A fleet's per-home per-step series over its full horizon.
fn fleet_series(configs: Vec<DwellingConfig>, n_threads: usize) -> Vec<Vec<Vec<u64>>> {
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, n_threads).expect("the fleet builds");
    assert!(
        build_errors.is_empty(),
        "the fleet's homes must all build: {build_errors:?}"
    );
    let homes = fleet.len();
    let mut series: Vec<Vec<Vec<u64>>> = vec![Vec::new(); homes];
    while !fleet.is_finished() {
        let results = fleet.step().expect("the fleet steps");
        for (home, result) in results.iter().enumerate() {
            let step = result.as_ref().expect("the home's step runs");
            let telem = fleet.telemetry(home).expect("the home's telemetry");
            let mut step_bits = vec![step.net_electric_power_w.to_bits()];
            for p in &telem.equipment_power_w {
                step_bits.push(p.to_bits());
            }
            for s in &telem.equipment_soc {
                step_bits.push(s.to_bits());
            }
            series[home].push(step_bits);
        }
    }
    series
}

/// Under the fleet, each home's series is bitwise the standalone run's
/// series with the same master seed and building id, at every thread count:
/// the parallel construction must not reorder, re-seed or share a home's
/// streams relative to the serial build.
#[test]
fn fleet_stepping_propagates_the_master_seed_bitwise() {
    let _exclusive = BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let standalone_1 = standalone_series(cz5a_config(42, 1));
    let standalone_2 = standalone_series(cz5a_config(42, 2));

    for n_threads in [0usize, 1, 2] {
        let fleet = fleet_series(vec![cz5a_config(42, 1), cz5a_config(42, 2)], n_threads);
        assert_eq!(
            fleet[0], standalone_1,
            "fleet home 1's stochastic series must be bitwise the standalone \
             run's at n_threads={n_threads}: a difference is a stream the \
             fleet's construction or stepping re-seeded, shared or advanced \
             differently"
        );
        assert_eq!(
            fleet[1], standalone_2,
            "fleet home 2's stochastic series must be bitwise the standalone \
             run's at n_threads={n_threads}"
        );
    }
}

/// A multi-home fleet over a site whose UTC offset resolves through the
/// coordinate lookup builds bitwise-identically at every thread count, and its
/// homes share one forcing build: the three homes over one weather file and one
/// grid move `FORCING_COMPUTATIONS` by one per fleet, not one per home, so the
/// parallel construction does not redundantly rebuild the shared forcing table.
#[test]
fn coordinate_lookup_fleet_construction_is_bitwise_stable_and_shares_forcing() {
    let _exclusive = BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The premise: this fixture pair resolves its UTC offset through the
    // coordinate lookup, not a declared offset (the same resolution each
    // dwelling's site read performs).
    let building = hares_input::parse_hpxml(
        &project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("the base HPXML parses");
    let weather = hares_input::parse_weather(
        project_root().join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"),
    )
    .expect("the ResStock weather parses");
    let location = hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &hares_input::SiteLocationOverride::default(),
    );
    assert_eq!(
        location.utc_offset_source,
        hares_input::FieldSource::TimezoneLookup,
        "the fixture pair must exercise the coordinate lookup, not a declared offset"
    );

    let homes = 3i64;
    let configs: Vec<DwellingConfig> = (1..=homes).map(coordinate_lookup_config).collect();

    let before = FORCING_COMPUTATIONS.load(Ordering::Relaxed);
    let series: Vec<Vec<Vec<Vec<u64>>>> = [0usize, 1, 2]
        .into_iter()
        .map(|n_threads| fleet_series(configs.clone(), n_threads))
        .collect();
    let after = FORCING_COMPUTATIONS.load(Ordering::Relaxed);

    assert_eq!(
        after - before,
        3,
        "each fleet build must compute the one shared forcing table once, \
         not once per home"
    );
    for (n_threads, fleet) in [0usize, 1, 2].into_iter().zip(&series) {
        assert_eq!(
            fleet, &series[0],
            "the coordinate-lookup fleet's per-home series must be bitwise \
             identical at n_threads={n_threads}"
        );
    }
}

/// The streaming fleet entry point preserves the standalone home's seeded
/// series too: its hourly aggregate is the step-order mean of the same net
/// power values, bitwise.
#[test]
fn fleet_simulate_matches_standalone_stochastic_power_bitwise() {
    let _exclusive = BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut config = cz5a_config(42, 1);
    let fixture = project_root().join("tests/fixtures/resstock/2025.1/bldg0019694");
    config.hpxml = hares_input::InputSource::Path(fixture.join("home.xml"));
    config.schedule = Some(hares_input::InputSource::Path(
        fixture.join("in.schedules.csv"),
    ));
    config.weather = hares_input::WeatherInput::Path(
        project_root().join("tests/fixtures/resstock/2025.1/weather/G5300330_2018.csv"),
    );
    config.settings.sim_config.weather_year = hares_input::WeatherYear::Actual;
    let offset = hares_core::dwelling::site_offset(&config).expect("the site offset resolves");
    config.settings.sim_config.start_time = offset
        .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
        .single()
        .expect("the local start is valid");
    let standalone = standalone_series(config.clone());
    let result = Fleet::from_buildings(vec![config])
        .expect("the home config is valid for a fleet")
        .simulate(
            &FleetReport {
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::Hourly,
                health_policy: hares_input::HealthPolicy::default(),
            },
            2,
            std::num::NonZeroUsize::new(1).expect("one home per chunk"),
        )
        .expect("the streaming fleet runs");
    assert_eq!(result.homes[0].status, hares_fleet::HomeStatus::Ok);

    let power_slot = result
        .aggregate
        .schema_ref()
        .fields()
        .iter()
        .position(|field| field.name() == "Total Electric Power (kW)")
        .expect("the aggregate carries total electric power");
    let power = result
        .aggregate
        .column(power_slot)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("total electric power is f64");
    let actual: Vec<u64> = power
        .iter()
        .map(|value| value.expect("covered power").to_bits())
        .collect();
    let expected: Vec<u64> = standalone
        .as_chunks::<4>()
        .0
        .iter()
        .map(|hour| {
            (hour
                .iter()
                .map(|step| f64::from_bits(step[0]) / 1000.0)
                .sum::<f64>()
                / 4.0)
                .to_bits()
        })
        .collect();
    assert_eq!(actual, expected);
}

/// Two homes that differ only in building id draw different streams under
/// the same master seed, and the same home under a different master seed
/// draws differently again: the master seed propagates through the
/// derivation to every home.
#[test]
fn the_master_seed_and_the_building_id_mix_in_the_streams() {
    let _exclusive = BUILD_EXCLUSIVITY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fleet = fleet_series(
        vec![cz5a_config(42, 1), cz5a_config(42, 2), cz5a_config(43, 1)],
        2,
    );
    assert_ne!(
        fleet[0], fleet[1],
        "two homes identical but for their building id must draw different \
         streams under one master seed"
    );
    assert_ne!(
        fleet[0], fleet[2],
        "the same home under a different master seed must draw different \
         streams"
    );
}
