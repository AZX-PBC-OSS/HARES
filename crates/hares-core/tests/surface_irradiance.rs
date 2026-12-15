//! Per-surface solar irradiance is computed on the fly each step from the
//! step's sky and the manager's own surface geometry: repeated and
//! independently constructed dwellings publish bitwise identical frames, the
//! forcing-table path equals the per-step forcing path, a PV-bearing home
//! matches, and the published irradiance is exactly the legacy per-surface
//! Perez result in surface order.
//!
//! These are the replacement for the former annual per-surface memoization's
//! acceptance tests: its bitwise parity, PV parity and single
//! forcing-construction witnesses remain, now against the on-the-fly
//! projection it was replaced by.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::{Array, Float64Array, RecordBatch};
use arrow::compute::concat_batches;
use chrono::{DateTime, Duration};

use hares_core::environment::SurfaceGeometry;
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingBlueprintBuilder, DwellingSettings,
    FORCE_PER_STEP_FORCING, FORCING_COMPUTATIONS, SimulationConfig,
};
use hares_physics::solar::{
    OMNI_AZIMUTH_SAMPLES, SkyIrradiance, SunPosition, SurfaceOrientation,
    omni_directional_irradiance, perez_tilted_irradiance,
};

/// The `FORCING_COMPUTATIONS` counter is process-global, and its assertion
/// assumes no sibling construction or drop runs between the two samples (the
/// forcing tests' exclusivity rule; nextest runs each test in its own process,
/// in-process runners share threads).
static COUNTER_EXCLUSIVITY: Mutex<()> = Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a() -> PathBuf {
    repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn cz4a_pv() -> PathBuf {
    repo_root().join("tests/fixtures/parity/cz4a_pv_only")
}

fn start_at(rfc3339: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(rfc3339).expect("start time")
}

fn sim_config(start_time: DateTime<chrono::FixedOffset>, days: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::days(days),
        time_res: Duration::seconds(900),
        reports: vec![hares_input::ReportSpec {
            name: "frame".to_owned(),
            selection: hares_input::Selection::Verbosity(2),
            frequency: Default::default(),
            destination: hares_input::Destination::Memory,
        }],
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
    }
}

fn cz4a_settings(start_time: DateTime<chrono::FixedOffset>, days: i64) -> DwellingSettings {
    DwellingSettings {
        sim_config: sim_config(start_time, days),
        overrides: None,
        bldg_id: 1,
        patches: None,
    }
}

fn cz4a_config(start_time: DateTime<chrono::FixedOffset>, days: i64) -> hares_core::DwellingConfig {
    hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(cz4a().join("weather.epw")),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: cz4a_settings(start_time, days),
    }
}

fn cz4a_pv_config(
    start_time: DateTime<chrono::FixedOffset>,
    days: i64,
) -> hares_core::DwellingConfig {
    hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a_pv().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(
            cz4a_pv().join("schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(cz4a_pv().join("weather.epw")),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: cz4a_settings(start_time, days),
    }
}

fn run_frame(config: &hares_core::DwellingConfig) -> RecordBatch {
    let mut dwelling = Dwelling::from_config(config.clone()).expect("build");
    let result = dwelling.simulate().expect("run");
    let batches: Vec<_> = result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect();
    let schema = batches.first().expect("the run recorded rows").schema();
    concat_batches(&schema, &batches).expect("batches of one run share a schema")
}

/// Runs one config twice, once over the shared forcing table and once with
/// the per-step forcing computation, and returns both runs' memory frames.
fn forcing_table_and_per_step_frames(
    config: &hares_core::DwellingConfig,
) -> (RecordBatch, RecordBatch) {
    let table_run = run_frame(config);
    FORCE_PER_STEP_FORCING.store(true, Ordering::SeqCst);
    let per_step_run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_frame(config)));
    FORCE_PER_STEP_FORCING.store(false, Ordering::SeqCst);
    (table_run, per_step_run.expect("per-step run"))
}

/// Asserts every column of `actual` equals `expected` bitwise; `Float64`
/// columns compare bit patterns so a `-0.0`/`0.0` or NaN-payload change is a
/// difference, not an equality.
fn assert_frames_bitwise_equal(expected: &RecordBatch, actual: &RecordBatch, context: &str) {
    assert_eq!(
        expected.schema(),
        actual.schema(),
        "{context}: column sets differ"
    );
    assert_eq!(
        expected.num_rows(),
        actual.num_rows(),
        "{context}: row counts differ"
    );
    for (field, (want, got)) in expected
        .schema()
        .fields()
        .iter()
        .zip(expected.columns().iter().zip(actual.columns()))
    {
        let name = field.name();
        match (
            want.as_any().downcast_ref::<Float64Array>(),
            got.as_any().downcast_ref::<Float64Array>(),
        ) {
            (Some(want), Some(got)) => {
                assert_eq!(
                    want.nulls(),
                    got.nulls(),
                    "{context}: column '{name}': null masks differ"
                );
                for (row, (w, g)) in want.values().iter().zip(got.values()).enumerate() {
                    assert_eq!(
                        w.to_bits(),
                        g.to_bits(),
                        "{context}: column '{name}' row {row}: {w} vs {g}"
                    );
                }
            }
            _ => assert_eq!(
                want.to_data(),
                got.to_data(),
                "{context}: column '{name}' differs"
            ),
        }
    }
}

/// Asserts the published per-surface irradiance equals the legacy per-surface
/// Perez calls bit for bit: one entry per registered surface, in the manager's
/// own order, each carrying the surface's id and the exact bits the public
/// `perez_tilted_irradiance` / `omni_directional_irradiance` produce from the
/// step's own weather and solar position.
fn assert_published_irradiance_matches_legacy_surface_calls(dwelling: &Dwelling, context: &str) {
    let state = dwelling.latest_env();
    let manager = &dwelling.environment;
    let weather = &state.weather;
    let surfaces = manager.surface_geometry();
    assert_eq!(
        weather.solar_irradiance.len(),
        surfaces.len(),
        "{context}: one irradiance entry per registered surface"
    );
    // The manager's own derivations, reconstructed from the published step:
    // the zenith is the same `(90 - altitude).max(0.0)` it applies, and the
    // day of year round-trips through the published `f64` exactly.
    let solar_zenith_deg = (90.0 - weather.solar_altitude_deg).max(0.0);
    let day_of_year = weather.day_of_year as u32;
    let elevation_m = manager.weather_meta().elevation_m;
    let sky = SkyIrradiance {
        ghi: weather.ghi_w_m2,
        dni: weather.dni_w_m2,
        dhi: weather.dhi_w_m2,
    };
    let sun = SunPosition {
        zenith_deg: solar_zenith_deg,
        azimuth_deg: weather.solar_azimuth_deg,
        day_of_year,
    };
    for (index, (surface, actual)) in surfaces.iter().zip(&weather.solar_irradiance).enumerate() {
        assert_eq!(
            actual.surface_id, surface.surface_id,
            "{context}: entry {index} must carry the surface's own id, in order"
        );
        let expected = if surface.omni_directional {
            omni_directional_irradiance(
                surface.surface_id,
                sky,
                sun,
                surface.tilt_deg,
                weather.ground_albedo,
                OMNI_AZIMUTH_SAMPLES,
                elevation_m,
            )
        } else {
            perez_tilted_irradiance(
                surface.surface_id,
                sky,
                sun,
                SurfaceOrientation {
                    tilt_deg: surface.tilt_deg,
                    azimuth_deg: surface.azimuth_deg,
                },
                weather.ground_albedo,
                elevation_m,
            )
        };
        assert_eq!(
            actual.direct_w_m2.to_bits(),
            expected.direct_w_m2.to_bits(),
            "{context}: surface {} direct bits",
            surface.surface_id
        );
        assert_eq!(
            actual.diffuse_w_m2.to_bits(),
            expected.diffuse_w_m2.to_bits(),
            "{context}: surface {} diffuse bits",
            surface.surface_id
        );
        assert_eq!(
            actual.reflected_w_m2.to_bits(),
            expected.reflected_w_m2.to_bits(),
            "{context}: surface {} reflected bits",
            surface.surface_id
        );
        assert_eq!(
            actual.angle_of_incidence_rad.to_bits(),
            expected.angle_of_incidence_rad.to_bits(),
            "{context}: surface {} angle-of-incidence bits",
            surface.surface_id
        );
    }
}

/// One set of shared cz4a handles: the weather, schedule, defaults and HPXML
/// parsed once, shared by every blueprint the tests build from them.
struct SharedCz4a {
    weather: Arc<hares_input::ParsedWeather>,
    schedule: Arc<hares_input::ParsedSchedule>,
    defaults: Arc<hares_input::ParsedDefaults>,
    hpxml: Arc<hares_input::ParsedHpxml>,
}

impl SharedCz4a {
    fn new() -> Self {
        let weather = Arc::new(
            hares_input::ParsedWeather::parse(&hares_input::WeatherInput::Path(
                cz4a().join("weather.epw"),
            ))
            .expect("weather parses"),
        );
        let schedule = Arc::new(
            hares_input::ParsedSchedule::parse(
                &hares_input::InputSource::Path(cz4a().join("schedule.csv")),
                Some(weather.meta()),
            )
            .expect("schedule parses"),
        );
        let defaults = Arc::new(
            hares_input::ParsedDefaults::parse(&hares_input::DefaultsSource::directory(
                repo_root().join("python/hares/defaults"),
            ))
            .expect("defaults load"),
        );
        let hpxml = Arc::new(
            hares_input::ParsedHpxml::parse(&hares_input::InputSource::Path(
                cz4a().join("building.xml"),
            ))
            .expect("hpxml parses"),
        );
        Self {
            weather,
            schedule,
            defaults,
            hpxml,
        }
    }

    /// A blueprint over the shared handles, so the forcing table resolves once
    /// across every blueprint these tests build.
    fn blueprint(&self, bldg_id: i64) -> Arc<DwellingBlueprint> {
        let inputs = hares_input::ParsedInputs::from_handles(
            Arc::clone(&self.hpxml),
            Some(Arc::clone(&self.schedule)),
            Arc::clone(&self.weather),
            Arc::clone(&self.defaults),
            None,
        )
        .expect("the shared inputs assemble");
        let mut settings = cz4a_settings(start_at("2023-01-01T00:00:00-07:00"), 2);
        settings.bldg_id = bldg_id;
        DwellingBlueprintBuilder::new(inputs, settings)
            .expect("the builder builds")
            .freeze()
            .expect("the blueprint freezes")
    }
}

/// Repeated and independently constructed dwellings of one config publish
/// bitwise identical frames: the on-the-fly per-surface computation is a pure
/// function of each run's own inputs, so two constructions cannot diverge.
#[test]
fn repeated_and_independent_builds_publish_bitwise_identical_frames() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = cz4a_config(start_at("2023-01-01T00:00:00-07:00"), 2);
    let frame_a = run_frame(&config);
    let frame_b = run_frame(&config);
    assert_frames_bitwise_equal(&frame_a, &frame_b, "two independent builds of one config");
}

/// The shared forcing table's run equals the per-step forcing computation's
/// run bitwise: memoizing the step-invariant forcing changes no published bit.
#[test]
fn the_forcing_table_run_equals_the_per_step_forcing_run() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = cz4a_config(start_at("2023-01-01T00:00:00-07:00"), 2);
    let (table_run, per_step_run) = forcing_table_and_per_step_frames(&config);
    assert_frames_bitwise_equal(
        &table_run,
        &per_step_run,
        "the forcing-table run vs the per-step-forcing run",
    );
}

/// A PV-bearing home: the surfaces a PV registration appends are computed on
/// the fly beside the envelope's, and the run equals the per-step forcing
/// computation's frame bitwise.
#[test]
fn a_pv_bearing_home_matches_the_per_step_forcing_run() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let start = start_at("2023-01-01T00:00:00-07:00");
    let (table_run, per_step_run) = forcing_table_and_per_step_frames(&cz4a_pv_config(start, 2));
    assert_frames_bitwise_equal(
        &table_run,
        &per_step_run,
        "the PV-bearing home's forcing-table run vs the per-step-forcing run",
    );
}

/// The blueprint's first build resolves the forcing table once: the counter's
/// construction increment moves by one, and the per-surface projection adds no
/// forcing computation of its own.
#[test]
fn one_blueprint_build_moves_the_forcing_counter_once() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before = FORCING_COMPUTATIONS.load(Ordering::SeqCst);
    let shared = SharedCz4a::new();
    let bp = shared.blueprint(1);
    let _dwelling = bp.build().expect("build");
    let after = FORCING_COMPUTATIONS.load(Ordering::SeqCst);
    assert_eq!(
        after - before,
        1,
        "one blueprint build over fresh handles resolves the forcing table once; \
         the on-the-fly per-surface projection reads it, it does not recompute it"
    );
}

/// The published irradiance is exact and ordered: a PV-free home's daylit
/// steps publish one entry per registered surface, in the manager's own order,
/// each entry bitwise the public per-surface Perez result. An omnidirectional
/// surface and single-azimuth surfaces sharing the same tilt and azimuth bits
/// (both raw and normalized) are registered together so deduplication must keep
/// omnidirectional and directional evaluations distinct.
#[test]
fn published_irradiance_is_exact_and_ordered_against_legacy_surface_calls() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut dwelling = Dwelling::from_config(cz4a_config(start_at("2023-06-21T12:00:00-07:00"), 1))
        .expect("the dwelling builds");
    dwelling
        .environment
        .register_pv_surface(SurfaceGeometry {
            surface_id: 900_001,
            azimuth_deg: 180.0,
            tilt_deg: 30.0,
            area_m2: 1.0,
            omni_directional: true,
        })
        .expect("the omnidirectional surface registers");
    dwelling
        .environment
        .register_pv_surface(SurfaceGeometry {
            surface_id: 900_002,
            azimuth_deg: 180.0,
            tilt_deg: 30.0,
            area_m2: 1.0,
            omni_directional: false,
        })
        .expect("the single-azimuth surface sharing exact tilt/azimuth bits registers");
    dwelling
        .environment
        .register_pv_surface(SurfaceGeometry {
            surface_id: 900_003,
            azimuth_deg: 0.0,
            tilt_deg: 30.0,
            area_m2: 1.0,
            omni_directional: false,
        })
        .expect("the north single-azimuth surface sharing normalized key bits registers");
    for step in 0..4 {
        dwelling.step().expect("the dwelling steps");
        let published = &dwelling.latest_env().weather.solar_irradiance;
        assert!(
            published
                .iter()
                .any(|irr| irr.direct_w_m2 > 0.0 || irr.diffuse_w_m2 > 0.0),
            "step {step}: the midday run must publish nonzero irradiance, or the \
             bitwise parity is vacuous"
        );
        let omni = published
            .iter()
            .find(|irr| irr.surface_id == 900_001)
            .expect("omnidirectional surface published");
        let south_single = published
            .iter()
            .find(|irr| irr.surface_id == 900_002)
            .expect("south single-azimuth surface published");
        let north_single = published
            .iter()
            .find(|irr| irr.surface_id == 900_003)
            .expect("north single-azimuth surface published");
        assert_ne!(
            omni.direct_w_m2.to_bits(),
            south_single.direct_w_m2.to_bits(),
            "step {step}: omnidirectional and south single-azimuth surfaces at identical \
             (tilt, azimuth) must not collapse to the same direct irradiance"
        );
        assert_ne!(
            omni.direct_w_m2.to_bits(),
            north_single.direct_w_m2.to_bits(),
            "step {step}: omnidirectional and zero-azimuth single-azimuth surfaces at identical \
             tilt must not collapse to the same direct irradiance"
        );
        assert_published_irradiance_matches_legacy_surface_calls(
            &dwelling,
            &format!("step {step}"),
        );
    }

    // The same surface id re-registered with a new orientation must publish
    // the new orientation's irradiance, not the evicted geometry's: the plan
    // keys on orientation bits, not the surface id, so a reorientation that
    // keeps the id still rebuilds the binding.
    dwelling.environment.retain_pv_surfaces(&[]);
    dwelling
        .environment
        .register_pv_surface(SurfaceGeometry {
            surface_id: 900_001,
            azimuth_deg: 90.0,
            tilt_deg: 60.0,
            area_m2: 1.0,
            omni_directional: false,
        })
        .expect("the reoriented surface registers");
    for step in 0..2 {
        dwelling.step().expect("the dwelling steps");
        assert_published_irradiance_matches_legacy_surface_calls(
            &dwelling,
            &format!("reoriented step {step}"),
        );
    }
}
