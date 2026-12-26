//! The `DwellingBlueprint::validate()` acceptance: every assembly-time
//! check runs, and the resolved model is readable, without running a step.
//! `validate()` and `build()` fail identically on an infeasible input, and
//! a valid blueprint's read-back equals the built dwelling's.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

/// The step-count probes (`validate_runs_no_step`,
/// `blueprint_catalogue_equals_built_dwelling_catalogue`) reset the
/// process-global step counter and assert absolute reads: the samples
/// assume no sibling dwelling steps between them. nextest's process
/// isolation gives each probe its own process, where the lock is
/// uncontended; in-process runners (the coverage job's llvm-cov cargo
/// test) execute the tests on shared threads, so every test here holds
/// the lock for its whole body and the samples read the counter alone.
static STEP_COUNT_EXCLUSIVITY: Mutex<()> = Mutex::new(());

use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{
    DwellingBlueprint, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings,
    ResolvedBoundary, ResolvedClock, ResolvedLayer, ResolvedModel,
};
use hares_input::Building;
use hares_input::hpxml::BoundaryType;
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs,
    ParsedSchedule, ParsedWeather, ReportSpec, Selection, SimulationConfig, SiteLocationOverride,
    WeatherInput,
};
use hares_output::Catalogue;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn site_offset() -> FixedOffset {
    FixedOffset::east_opt(-7 * 3600).expect("offset")
}

fn start_at() -> DateTime<FixedOffset> {
    site_offset()
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("start")
}

fn sim_config(duration_s: i64, step_s: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start_at(),
        duration: Duration::seconds(duration_s),
        time_res: Duration::seconds(step_s),
        reports: vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: Destination::Memory,
        }],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
    }
}

/// The full-year hourly inputs: the gas furnace fixture.
fn cz2a_config(
    duration_s: i64,
    step_s: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(fixture.join("weather.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(duration_s, step_s),
            overrides,
            bldg_id: 1,
            patches: None,
        },
    }
}

/// An override that sets the furnace's AFUE to 1.33, outside [0, 1].
fn afue_above_one_config() -> DwellingConfig {
    cz2a_config(
        48 * 3600,
        900,
        Some(serde_json::json!({"Gas Furnace": {"afue": 1.33}})),
    )
}

/// The full-year `validate()` configuration: the read-back a caller checks
/// a table's row count against.
fn full_year_blueprint() -> Arc<DwellingBlueprint> {
    DwellingBlueprint::from_config(cz2a_config(365 * 24 * 3600, 3600, None))
        .expect("the blueprint builds")
}

/// An infeasible input fails `validate()` with the run-time message: the
/// AFUE of 1.33 the gas furnace's typed config rejects, and `validate()`
/// and `build()` return equal errors, compared both as `PartialEq` and by
/// their `Display`.
#[test]
fn validate_rejects_afue_above_one_with_run_time_message() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = afue_above_one_config();
    let blueprint = DwellingBlueprint::from_config(config.clone()).expect("the blueprint builds");
    let validated = blueprint.validate().expect_err("the AFUE is infeasible");
    let built = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .build()
        .err()
        .expect("the build fails on the same input");
    assert_eq!(validated, built, "the two errors are equal");
    assert_eq!(validated.to_string(), built.to_string());
    assert!(
        validated.to_string().contains("afue"),
        "the error names the run-time cause: {validated}"
    );
}

/// `validate()` runs no step: the process-wide step counter reads 0 after
/// it, and the same counter reads 3 after three stepped calls on the built
/// dwelling, so the pin discriminates.
#[test]
fn validate_runs_no_step() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let blueprint = full_year_blueprint();
    hares_core::step_counts::reset();
    blueprint.validate().expect("the blueprint validates");
    assert_eq!(hares_core::step_counts::steps_run(), 0);

    let mut dwelling = blueprint.build().expect("the dwelling builds");
    for _ in 0..3 {
        dwelling.step().expect("the step runs");
    }
    assert_eq!(hares_core::step_counts::steps_run(), 3);
}

/// `validate()` equals the built dwelling's read-back: the same assembly,
/// the same `ResolvedModel`.
#[test]
fn validate_equals_built_dwelling_resolved_model() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let blueprint = full_year_blueprint();
    let validated: ResolvedModel = blueprint.validate().expect("the blueprint validates");
    let dwelling = blueprint.build().expect("the dwelling builds");
    assert_eq!(&validated, dwelling.resolved_model());
}

/// The read-back's clock reports the first step's local standard time, the
/// site offset, the step and the simulated step count of the configured
/// horizon: a full year at 3600 s starting `2023-01-01T00:00:00-07:00` is
/// 8760 steps at a -25200 s offset.
#[test]
fn resolved_clock_reports_steps() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let blueprint = full_year_blueprint();
    let model = blueprint.validate().expect("the blueprint validates");
    let clock: ResolvedClock = model.clock;
    assert_eq!(clock.steps, 8760);
    assert_eq!(clock.time_res_s, 3600);
    assert_eq!(clock.utc_offset_s, -25200);
    assert_eq!(
        clock.start.format("%Y-%m-%dT%H:%M:%S").to_string(),
        "2023-01-01T00:00:00"
    );
}

/// The blueprint's catalogue equals the built dwelling's: the same
/// assembly, the equipment and the auto-registered actors, with no warm-up
/// and no step.
#[test]
fn blueprint_catalogue_equals_built_dwelling_catalogue() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let blueprint = full_year_blueprint();
    hares_core::step_counts::reset();
    let from_blueprint: Arc<Catalogue> = blueprint.catalogue().expect("the catalogue builds");
    assert_eq!(hares_core::step_counts::steps_run(), 0);
    let dwelling = blueprint.build().expect("the dwelling builds");
    let from_dwelling = dwelling.catalogue();
    assert_eq!(from_blueprint.digest(), from_dwelling.digest());
    assert_eq!(from_blueprint.len(), from_dwelling.len());
    assert!(!from_blueprint.is_empty(), "the catalogue holds variables");
}

/// Every resolved boundary carries its identity and its layer stack: the
/// read-back names each boundary once, and the opaque boundaries built
/// from the LUT report the layers the physics consumes.
#[test]
fn resolved_boundaries_carry_identity_and_layers() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let blueprint = full_year_blueprint();
    let model = blueprint.validate().expect("the blueprint validates");
    let boundaries: &[ResolvedBoundary] = &model.boundaries;
    assert!(!boundaries.is_empty(), "the building has boundaries");
    let ids: std::collections::HashSet<&str> = boundaries.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(ids.len(), boundaries.len(), "every id appears once");
    let layered = boundaries
        .iter()
        .filter(|b| !matches!(b.kind, BoundaryType::Slab))
        .filter(|b| !b.layers.is_empty())
        .count();
    assert!(layered > 0, "the LUT serves the opaque boundaries");
    let slab = boundaries
        .iter()
        .find(|b| matches!(b.kind, BoundaryType::Slab))
        .expect("the fixture has a slab");
    assert!(
        !slab.layers.is_empty(),
        "the Kiva-coupled slab keeps its real concrete/carpet RC stack"
    );
    for boundary in boundaries {
        for layer in &boundary.layers {
            let ResolvedLayer { r_m2k_w, c_j_m2k } = *layer;
            assert!(r_m2k_w.is_finite() && r_m2k_w >= 0.0);
            assert!(c_j_m2k.is_finite() && c_j_m2k >= 0.0);
        }
        assert!(boundary.films_m2k_w.is_finite());
        assert!(boundary.r_effective_m2k_w.is_finite() && boundary.r_effective_m2k_w > 0.0);
        assert!(boundary.c_j_k.is_finite());
    }
}

/// Assemble a blueprint from a programmatic mutation of the overhung fixture:
/// the mutation runs on a clone of the parsed building, and the handles reuse
/// the fixture's own weather, schedule and defaults. Returns the blueprint and
/// the boundary index the mutation returned (the surface id the wiring uses).
fn blueprint_from_mutated_building(
    mutate: impl FnOnce(&mut Building) -> usize,
) -> (Arc<DwellingBlueprint>, usize) {
    let fixture = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let parsed = ParsedHpxml::parse(&InputSource::Path(fixture.join("building.xml")))
        .expect("the fixture parses");
    let mut building = (*parsed.building()).clone();
    let index = mutate(&mut building);

    let weather = Arc::new(
        ParsedWeather::parse(&WeatherInput::Path(fixture.join("weather.epw")))
            .expect("the weather parses"),
    );
    let schedule = Arc::new(
        ParsedSchedule::parse(
            &InputSource::Path(fixture.join("schedule.csv")),
            Some(weather.meta()),
        )
        .expect("the schedule parses"),
    );
    let defaults = Arc::new(
        ParsedDefaults::parse(&DefaultsSource::directory(
            project_root().join("python/hares/defaults"),
        ))
        .expect("the defaults load"),
    );
    let inputs = ParsedInputs::from_handles(
        Arc::new(ParsedHpxml::from_building(building)),
        Some(schedule),
        weather,
        defaults,
        None,
    )
    .expect("the inputs assemble");
    let blueprint = DwellingBlueprintBuilder::new(
        inputs,
        DwellingSettings {
            sim_config: sim_config(3600, 900),
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
    )
    .expect("the blueprint builds")
    .freeze()
    .expect("the blueprint freezes");
    (blueprint, index)
}

/// The fixture's Window1 boundary index.
fn window1_index(building: &Building) -> usize {
    building
        .boundaries
        .iter()
        .position(|boundary| {
            boundary.boundary_type == BoundaryType::Window && boundary.id == "Window1"
        })
        .expect("the fixture declares the Window1 boundary")
}

/// The fixture's Window1 record carries an overhang, so the mutation that
/// drops it is not vacuous.
fn window1_declares_an_overhang(building: &Building) -> bool {
    let index = window1_index(building);
    building
        .fenestration(
            &building.boundaries[index].boundary_type,
            &building.boundaries[index].id,
        )
        .and_then(|window| window.overhang)
        .is_some()
}

/// A programmatic building can attach an overhang to a non-vertical window.
/// The effective-overhang filter drops it across the environment, the solver,
/// the exterior LWR and the resolved read-back, and the assembly warns exactly
/// once naming the boundary.
#[test]
fn a_non_vertical_window_overhang_warns_once_and_resolves_to_none() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (blueprint, index) = blueprint_from_mutated_building(|building| {
        assert!(
            window1_declares_an_overhang(building),
            "Window1 must declare an overhang, or the drop is vacuous"
        );
        let index = window1_index(building);
        building.boundaries[index].tilt_deg = Some(45.0);
        index
    });

    let dwelling = blueprint.build().expect("the dwelling builds");
    let model = dwelling.resolved_model();
    let warnings: Vec<&str> = model
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("non-vertical"))
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "exactly one non-vertical overhang warning, got {warnings:?}"
    );
    assert!(
        warnings[0].contains("Window1"),
        "the warning names the boundary: {}",
        warnings[0]
    );
    let window1 = model
        .windows
        .iter()
        .find(|window| window.id == "Window1")
        .expect("Window1 resolves");
    assert!(
        window1.overhang.is_none(),
        "a non-vertical window must resolve to no effective overhang"
    );

    let surface_id = u32::try_from(index).expect("the index fits u32");
    let surface = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| surface.surface_id == surface_id)
        .expect("Window1 registers an environment surface");
    assert!(
        surface.overhang.is_none(),
        "the environment drops the non-vertical window's overhang"
    );
    let config = dwelling.thermal_solver().config();
    assert!(
        config
            .window_properties
            .get(&surface_id)
            .expect("Window1 has window properties")
            .overhang
            .is_none(),
        "the solver drops the non-vertical window's overhang"
    );
    let exterior = config
        .exterior_surfaces
        .iter()
        .find(|surface| surface.surface_id == surface_id)
        .expect("Window1 has an exterior surface");
    assert_eq!(
        exterior.sky_dome_factor, 1.0,
        "the exterior LWR correction reads no overhang for a non-vertical window"
    );
}

/// A vertical window whose exterior side is not outdoors (for example,
/// adjacent to an attic) is excluded from geometric overhang shading across
/// the environment, the solver and the resolved read-back, with one warning.
#[test]
fn a_non_exterior_window_overhang_warns_once_and_resolves_to_none() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (blueprint, index) = blueprint_from_mutated_building(|building| {
        assert!(
            window1_declares_an_overhang(building),
            "Window1 must declare an overhang, or the drop is vacuous"
        );
        let index = window1_index(building);
        building.boundaries[index].exterior = hares_types::ZoneRef::modelled("attic");
        index
    });

    let dwelling = blueprint.build().expect("the dwelling builds");
    let model = dwelling.resolved_model();
    let warnings: Vec<&str> = model
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("Window1"))
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "exactly one overhang warning for the non-exterior window, got {warnings:?}"
    );
    assert!(
        warnings[0].contains("non-exterior"),
        "the warning names the non-exterior guard: {}",
        warnings[0]
    );
    let surface_id = u32::try_from(index).expect("the index fits u32");
    let surface = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| surface.surface_id == surface_id)
        .expect("Window1 registers an environment surface");
    assert!(
        surface.overhang.is_none(),
        "the environment drops the non-exterior window's overhang"
    );
    assert!(
        !dwelling
            .thermal_solver()
            .config()
            .window_properties
            .contains_key(&surface_id),
        "a non-exterior window carries no exterior solar window properties"
    );
}

/// A programmatic building can attach an overhang to a skylight. The skylight
/// is non-vertical, so the filter drops it and the assembly warns exactly once;
/// an HPXML skylight never reaches this branch (its parser resolves the
/// overhang to `None` with its own warning), so it cannot double-warn.
#[test]
fn a_programmatic_skylight_overhang_warns_once_and_resolves_to_none() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (blueprint, _) = blueprint_from_mutated_building(|building| {
        assert!(
            window1_declares_an_overhang(building),
            "Window1 must declare an overhang, or the drop is vacuous"
        );
        let record = building
            .windows
            .iter()
            .position(|window| window.id == "Window1")
            .expect("Window1 has a fenestration record");
        let window = building.windows.remove(record);
        building.skylights.push(window);
        let index = window1_index(building);
        building.boundaries[index].boundary_type = BoundaryType::Skylight;
        index
    });

    let model = blueprint.validate().expect("the blueprint validates");
    let warnings: Vec<&str> = model
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("Window1"))
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "exactly one overhang warning for the skylight, got {warnings:?}"
    );
    let window1 = model
        .windows
        .iter()
        .find(|window| window.id == "Window1")
        .expect("the skylight resolves as a window record");
    assert!(
        window1.overhang.is_none(),
        "a skylight must resolve to no effective overhang"
    );
}

/// An HPXML skylight's overhang is rejected by the parser, before the
/// programmatic-boundary scan runs. Assembly forwards that one parse warning
/// without adding a second warning for the same declaration.
#[test]
fn an_hpxml_skylight_overhang_warns_only_during_parsing() {
    let _step_count_exclusive = STEP_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let path = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml");
    let xml = std::fs::read_to_string(path)
        .expect("the fixture reads")
        .replace(
            "</Enclosure>",
            r#"<Skylights>
  <Skylight>
    <SystemIdentifier id='SkylightOverhang'/>
    <AttachedToRoof idref='Roof1'/>
    <AttachedToFloor idref='Floor1'/>
    <Area>12.0</Area>
    <Azimuth>180</Azimuth>
    <UFactor>0.37</UFactor>
    <SHGC>0.3</SHGC>
    <Overhangs>
      <Depth>2.0</Depth>
      <DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>
      <DistanceToBottomOfWindow>5.0</DistanceToBottomOfWindow>
    </Overhangs>
  </Skylight>
</Skylights>
</Enclosure>"#,
        );
    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(xml.into());

    let model = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect("the skylight dwelling validates");

    let warnings: Vec<_> = model
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("SkylightOverhang"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "the parser's skylight warning is not repeated by assembly: {warnings:?}"
    );
    assert!(warnings[0].message.contains("non-vertical"));
    assert!(
        model
            .windows
            .iter()
            .find(|window| window.id == "SkylightOverhang")
            .expect("the skylight resolves")
            .overhang
            .is_none()
    );
}

/// `DwellingBlueprint::validate()` reports the controller metadata parsed
/// from HPXML `<ConnectedDevice>` on every HVAC entry, matching the built
/// dwelling's live accessor, and none on non-HVAC equipment.
#[test]
fn validate_exposes_connected_device_controller_metadata() {
    use hares_types::{
        HvacControllerConnectivity, HvacControllerMetadata, HvacControllerWiring,
        RemoteDrAddressability,
    };

    let fixture =
        project_root().join("tests/fixtures/hpxml/ochre_samples/base-hvac-connected-device.xml");
    let config = DwellingConfig {
        hpxml: InputSource::Path(fixture),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config(3600, 900), None, 1, None),
    };
    let blueprint = DwellingBlueprint::from_config(config.clone()).expect("the blueprint builds");
    let model = blueprint.validate().expect("the blueprint validates");
    let expected = HvacControllerMetadata::new(
        HvacControllerConnectivity::Smart {
            remote_dr_addressable: RemoteDrAddressability::Addressable,
        },
        HvacControllerWiring::Unspecified,
    );
    for name in ["Gas Furnace", "Air Conditioner"] {
        let entry = model
            .equipment
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} is in the resolved model"));
        let controller = entry
            .hvac_controller
            .unwrap_or_else(|| panic!("{name} exposes its controller"));
        assert_eq!(controller.metadata(), expected, "{name}");
    }
    assert!(
        model.equipment.iter().any(|entry| {
            entry.name != "Gas Furnace"
                && entry.name != "Air Conditioner"
                && entry.hvac_controller.is_none()
        }),
        "non-HVAC equipment exposes no controller"
    );

    let dwelling = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .build()
        .expect("the dwelling builds");
    for name in ["Gas Furnace", "Air Conditioner"] {
        let entry = model
            .equipment
            .iter()
            .find(|entry| entry.name == name)
            .expect("the entry exists");
        assert_eq!(
            entry.hvac_controller,
            dwelling.hvac_controller(name).expect("lookup succeeds"),
            "{name}"
        );
    }
}
