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
    OMNI_AZIMUTH_SAMPLES, OverhangGeometry, SkyIrradiance, SunPosition, SurfaceOrientation,
    omni_directional_irradiance, perez_tilted_irradiance_with_overhang,
};
use hares_types::SurfaceIrradiance;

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

fn canonical_weather() -> PathBuf {
    repo_root().join("data/examples/USA_CO_Denver.epw")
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
        physics_profile: hares_input::PhysicsProfile::default(),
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
    cz4a_config_with_hpxml(cz4a().join("building.xml"), start_time, days)
}

/// The cz4a run over a caller-supplied HPXML path: the overhang comparison
/// writes transformed fixtures to temporary paths and runs each.
fn cz4a_config_with_hpxml(
    hpxml: PathBuf,
    start_time: DateTime<chrono::FixedOffset>,
    days: i64,
) -> hares_core::DwellingConfig {
    hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(hpxml),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(canonical_weather()),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: cz4a_settings(start_time, days),
        zone_manifest: None,
    }
}

/// The sum of one f64 frame column over every recorded row.
fn column_sum(frame: &RecordBatch, name: &str) -> f64 {
    let column = frame
        .column_by_name(name)
        .unwrap_or_else(|| panic!("the frame carries '{name}'"));
    column
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap_or_else(|| panic!("'{name}' is an f64 column"))
        .values()
        .iter()
        .sum()
}

/// Remove every `<Overhangs>` block from an HPXML document: the unshaded twin
/// whose window aperture heights fall back to the 4 ft default the overhang
/// distances already carry.
fn strip_overhangs(xml: &str) -> String {
    const OPEN: &str = "<Overhangs>";
    const CLOSE: &str = "</Overhangs>";
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after.find(CLOSE).expect("an <Overhangs> block is closed") + CLOSE.len();
        rest = &after[end..];
    }
    out.push_str(rest);
    out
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
        weather: hares_input::WeatherInput::Path(canonical_weather()),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: cz4a_settings(start_time, days),
        zone_manifest: None,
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

/// Runs one config at verbosity 6, the tier that publishes the window
/// transmitted-solar and HVAC delivered columns the overhang comparison reads.
fn run_frame_at_full_verbosity(config: &hares_core::DwellingConfig) -> RecordBatch {
    let mut config = config.clone();
    config.settings.sim_config.reports[0].selection = hares_input::Selection::Verbosity(6);
    run_frame(&config)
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
/// `perez_tilted_irradiance_with_overhang` / `omni_directional_irradiance`
/// produce from the step's own weather and solar position.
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
            perez_tilted_irradiance_with_overhang(
                surface.surface_id,
                sky,
                sun,
                SurfaceOrientation {
                    tilt_deg: surface.tilt_deg,
                    azimuth_deg: surface.azimuth_deg,
                },
                weather.ground_albedo,
                elevation_m,
                surface.overhang,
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
            hares_input::ParsedWeather::parse(
                &hares_input::WeatherInput::Path(canonical_weather()),
            )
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
            overhang: None,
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
            overhang: None,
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
            overhang: None,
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
            overhang: None,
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

/// Geometric overhangs join the projection plan's orientation key: an unshaded
/// surface and a shaded window sharing `(tilt, azimuth)` evaluate distinctly,
/// two windows with distinct overhang dimensions evaluate distinctly, and two
/// windows with identical `(tilt, azimuth, overhang)` evaluate to the same
/// bits, each still the standalone `perez_tilted_irradiance_with_overhang`
/// result.
#[test]
fn overhang_shading_projects_distinctly_and_deduplicates() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut dwelling = Dwelling::from_config(cz4a_config(start_at("2023-06-21T12:00:00-07:00"), 1))
        .expect("the dwelling builds");
    let deep = OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid overhang");
    let shallow = OverhangGeometry::new(0.6, 0.2, 2.0).expect("valid overhang");
    for (surface_id, overhang) in [
        (920_001, None),
        (920_002, Some(deep)),
        (920_003, Some(shallow)),
        (920_004, Some(deep)),
    ] {
        dwelling
            .environment
            .register_pv_surface(SurfaceGeometry {
                surface_id,
                azimuth_deg: 180.0,
                tilt_deg: 90.0,
                area_m2: 1.0,
                omni_directional: false,
                overhang,
            })
            .expect("the overhang surface registers");
    }

    let mut saw_daylight = false;
    for step in 0..4 {
        dwelling.step().expect("the dwelling steps");
        let published = &dwelling.latest_env().weather.solar_irradiance;
        let get = |id: u32| {
            published
                .iter()
                .find(|irr| irr.surface_id == id)
                .unwrap_or_else(|| panic!("step {step}: surface {id} published"))
        };
        let unshaded = get(920_001);
        let shaded = get(920_002);
        let shallow_shaded = get(920_003);
        let shaded_twin = get(920_004);

        if unshaded.diffuse_w_m2 > 0.0 {
            saw_daylight = true;
            assert_ne!(
                unshaded.diffuse_w_m2.to_bits(),
                shaded.diffuse_w_m2.to_bits(),
                "step {step}: an unshaded surface and a shaded window sharing \
                 (tilt, azimuth) must not alias"
            );
            assert_ne!(
                shaded.diffuse_w_m2.to_bits(),
                shallow_shaded.diffuse_w_m2.to_bits(),
                "step {step}: two overhangs with distinct dimensions must not alias"
            );
        }
        assert_eq!(
            shaded.direct_w_m2.to_bits(),
            shaded_twin.direct_w_m2.to_bits(),
            "step {step}: identical (tilt, azimuth, overhang) share the beam evaluation"
        );
        assert_eq!(
            shaded.diffuse_w_m2.to_bits(),
            shaded_twin.diffuse_w_m2.to_bits(),
            "step {step}: identical (tilt, azimuth, overhang) share the diffuse evaluation"
        );
        assert_published_irradiance_matches_legacy_surface_calls(
            &dwelling,
            &format!("overhang step {step}"),
        );
    }
    assert!(
        saw_daylight,
        "the run must reach a daylight step, or the distinctness assertions are vacuous"
    );
}

/// An external `solar_override` is authoritative: it replaces the computed
/// plane-of-array irradiance for every surface, so a shaded window publishes
/// the override's value rather than any geometric overhang attenuation.
#[test]
fn a_solar_override_bypasses_geometric_overhang_shading() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut dwelling = Dwelling::from_config(cz4a_config(start_at("2023-06-21T12:00:00-07:00"), 1))
        .expect("the dwelling builds");
    let surfaces = dwelling.environment.surface_geometry().to_vec();
    assert!(
        surfaces.iter().any(|surface| surface.overhang.is_some()),
        "the fixture must carry a shaded window, or the bypass is vacuous"
    );
    let row: Vec<SurfaceIrradiance> = surfaces
        .iter()
        .map(|surface| SurfaceIrradiance {
            surface_id: surface.surface_id,
            direct_w_m2: 111.0,
            diffuse_w_m2: 222.0,
            reflected_w_m2: 333.0,
            angle_of_incidence_rad: 0.25,
        })
        .collect();
    dwelling
        .environment
        .set_solar_override(vec![row; 2])
        .expect("the override carrying every surface is accepted");

    for step in 0..2 {
        dwelling.step().expect("the dwelling steps");
        for irr in &dwelling.latest_env().weather.solar_irradiance {
            assert_eq!(
                irr.direct_w_m2.to_bits(),
                111.0_f64.to_bits(),
                "step {step} surface {}: the override's beam must publish unchanged",
                irr.surface_id
            );
            assert_eq!(
                irr.diffuse_w_m2.to_bits(),
                222.0_f64.to_bits(),
                "step {step} surface {}: the override's diffuse must publish unchanged",
                irr.surface_id
            );
        }
    }
}

/// End to end, an overhang lowers summer window transmitted solar and cooling
/// load against a stripped-overhang twin, the winter effect is physically
/// consistent, and a zero-depth twin (the OS-HPXML "no overhang" encoding)
/// is bit-identical to the stripped twin because both resolve to no overhang.
#[test]
fn overhang_shading_lowers_summer_solar_and_cooling_and_zero_depth_matches_stripped() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let base = std::fs::read_to_string(cz4a().join("building.xml")).expect("building.xml reads");
    // Normalize the two overhang pairs whose decimal distances (6.22 and
    // 10.22 ft) do not subtract to an exact 4 ft in binary: the parsed AFN
    // height must equal the 4 ft default the stripped twin falls back to, or a
    // 1 ULP height difference would make the twins differ in ventilation
    // rather than in overhang. The remaining pairs already give exactly 4 ft.
    let overhung_xml = base.replace("6.22", "6.0").replace("10.22", "10.0");
    let stripped = strip_overhangs(&overhung_xml);
    let zero_depth = overhung_xml.replace("<Depth>2.0</Depth>", "<Depth>0.0</Depth>");
    assert_ne!(
        stripped, overhung_xml,
        "the stripped twin drops the overhang blocks"
    );
    assert_eq!(
        overhung_xml.matches("<Depth>2.0</Depth>").count(),
        zero_depth.matches("<Depth>0.0</Depth>").count(),
        "every overhang depth is zeroed in the zero-depth twin"
    );

    let dir = tempfile::tempdir().expect("the temp dir exists");
    let overhung_path = dir.path().join("overhung.xml");
    let stripped_path = dir.path().join("stripped.xml");
    let zero_depth_path = dir.path().join("zero_depth.xml");
    std::fs::write(&overhung_path, &overhung_xml).expect("the overhung fixture writes");
    std::fs::write(&stripped_path, &stripped).expect("the stripped twin writes");
    std::fs::write(&zero_depth_path, &zero_depth).expect("the zero-depth twin writes");

    let mut summer_overhung_solar = 0.0;
    let mut summer_stripped_solar = 0.0;
    let mut summer_overhung_cooling = 0.0;
    let mut summer_stripped_cooling = 0.0;
    for (season, start) in [
        ("summer", "2023-07-15T00:00:00-06:00"),
        ("winter", "2023-01-15T00:00:00-07:00"),
    ] {
        let overhung = run_frame_at_full_verbosity(&cz4a_config_with_hpxml(
            overhung_path.clone(),
            start_at(start),
            3,
        ));
        let stripped_frame = run_frame_at_full_verbosity(&cz4a_config_with_hpxml(
            stripped_path.clone(),
            start_at(start),
            3,
        ));
        let zero_frame = run_frame_at_full_verbosity(&cz4a_config_with_hpxml(
            zero_depth_path.clone(),
            start_at(start),
            3,
        ));
        assert_frames_bitwise_equal(
            &stripped_frame,
            &zero_frame,
            &format!("{season}: the zero-depth twin vs the stripped twin"),
        );

        let overhung_solar = column_sum(&overhung, "Window Transmitted Solar Gain (W)");
        let stripped_solar = column_sum(&stripped_frame, "Window Transmitted Solar Gain (W)");
        if season == "summer" {
            summer_overhung_solar = overhung_solar;
            summer_stripped_solar = stripped_solar;
            summer_overhung_cooling = column_sum(&overhung, "HVAC Cooling Delivered (W)");
            summer_stripped_cooling = column_sum(&stripped_frame, "HVAC Cooling Delivered (W)");
        } else {
            assert!(
                overhung_solar <= stripped_solar,
                "winter: an overhang cannot add transmitted solar, overhung {overhung_solar} \
                 W vs stripped {stripped_solar} W"
            );
            let overhung_heating = column_sum(&overhung, "HVAC Heating Delivered (W)");
            let stripped_heating = column_sum(&stripped_frame, "HVAC Heating Delivered (W)");
            // An overhang also shrinks the window's view of the cold sky, so
            // its winter heating change can be negative even though it blocks
            // solar. Bound the net change by the transmitted-solar reduction
            // it intercepts rather than assuming a one-sided heating penalty.
            let winter_solar_reduction = stripped_solar - overhung_solar;
            let heating_change = overhung_heating - stripped_heating;
            assert!(
                heating_change.abs() <= winter_solar_reduction,
                "winter: an overhang's heating-load change ({heating_change} W) must stay \
                 within the transmitted-solar reduction it blocks ({winter_solar_reduction} W), \
                 overhung {overhung_heating} W vs stripped {stripped_heating} W"
            );
        }
    }
    assert!(
        summer_stripped_solar > 0.0,
        "the summer run must transmit window solar, or the comparison is vacuous"
    );
    assert!(
        summer_stripped_cooling > 0.0,
        "the summer run must call for cooling, or the comparison is vacuous"
    );
    assert!(
        summer_overhung_solar < summer_stripped_solar,
        "summer: the overhang lowers transmitted solar, overhung {summer_overhung_solar} W \
         vs stripped {summer_stripped_solar} W"
    );
    assert!(
        summer_overhung_cooling < summer_stripped_cooling,
        "summer: the overhang lowers cooling delivered, overhung {summer_overhung_cooling} W \
         vs stripped {summer_stripped_cooling} W"
    );
}
