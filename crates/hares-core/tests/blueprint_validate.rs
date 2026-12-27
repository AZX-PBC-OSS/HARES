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
        zone_manifest: None,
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
        zone_manifest: None,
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

/// The cz2a parity fixture's HPXML text, for tests that edit the document.
fn cz2a_xml_text() -> String {
    std::fs::read_to_string(
        project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the cz2a fixture reads")
}

/// The cz2a fixture with two gas furnaces (each serving `fraction` of the
/// heating load) sharing the heating axis, optionally naming the first as
/// primary.
fn cz2a_two_furnace_xml(fraction: &str, primary_first: bool) -> String {
    let base = cz2a_xml_text();
    let block_start = base.find("<HeatingSystem>").expect("heating system opens");
    let block_end = base
        .find("</HeatingSystem>")
        .expect("heating system closes")
        + "</HeatingSystem>".len();
    let block = &base[block_start..block_end];
    let first = block.replace(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>"),
    );
    assert_ne!(first, block, "the furnace carries its fraction");
    let second = first.replace("id='HeatingSystem1'", "id='HeatingSystem2'");
    let xml = base.replace(block, &format!("{first}{second}"));
    if primary_first {
        xml.replace(
            "<HVACPlant>",
            "<HVACPlant><PrimarySystems><PrimaryHeatingSystem idref=\"HeatingSystem1\"/></PrimarySystems>",
        )
    } else {
        xml
    }
}

/// Two conditioned zones with both setpoints (so the fixture's unbound
/// HVACControl is superseded by the manifest) and the HVAC/fan systems bound.
fn two_conditioned_manifest(extra_hvac_bindings: &str) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"
{extra_hvac_bindings}
"#
    )
}

/// A sidecar manifest splits the single-zone fixture into one conditioned
/// zone and one floating indoor room, with an explicit partition, doorway,
/// occupancy shares, and HVAC bindings.
fn multi_zone_manifest_config() -> DwellingConfig {
    let mut config = cz2a_config(4 * 3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='WholeVentilationFan'/>",
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 74.322432
volume_m3 = 181.227817
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 37.161216
volume_m3 = 90.613909

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = 12.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom-door"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.7

[[occupancy]]
zone_key = "sunroom"
share = 0.3
"#,
    )));
    config
}

#[test]
fn manifest_multi_zone_dwelling_steps_with_live_interzone_exchange() {
    use hares_core::Dwelling;
    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    assert_eq!(dwelling.resolved_model().zones.len(), 3);
    let living = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("living zone");
    assert_eq!(living.floor_area_m2, Some(74.322432));
    let mut saw_two_zone_temperatures = false;
    for _ in 0..8 {
        let step = dwelling.step().expect("multi-zone step runs");
        if step.zone_temperatures_c.len() >= 2 {
            saw_two_zone_temperatures = true;
            let (id_a, temp_a) = step.zone_temperatures_c[0];
            let (id_b, temp_b) = step.zone_temperatures_c[1];
            assert!(temp_a.is_finite() && temp_b.is_finite());
            assert_ne!(id_a, id_b);
        }
    }
    assert!(
        saw_two_zone_temperatures,
        "both modelled zones report temperatures"
    );
    let env = dwelling.latest_env();
    let living_temp = env
        .zones
        .iter()
        .find(|z| z.id.0 == 1)
        .unwrap()
        .temperature_c;
    let sunroom_temp = env
        .zones
        .iter()
        .find(|z| z.id.0 == 2)
        .unwrap()
        .temperature_c;
    assert!(
        (living_temp - sunroom_temp).abs() > 1e-6,
        "the floating room couples to the conditioned zone"
    );
}

#[test]
fn apportion_by_floor_area_materializes_explicit_load_and_occupancy_bindings() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(4 * 3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#,
    )));
    let mut dwelling =
        Dwelling::from_config(config).expect("the apportioned multi-zone dwelling builds");
    let names: Vec<String> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .map(|eq| eq.name.clone())
        .collect();
    assert_eq!(
        names.iter().filter(|name| name.starts_with("TV ")).count(),
        2,
        "area apportionment materializes explicit per-zone load instances: {names:?}"
    );
    let second = dwelling
        .resolved_model()
        .equipment
        .iter()
        .filter(|eq| eq.name.starts_with("TV "))
        .map(|eq| eq.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(second.len(), 2);
    let step = dwelling.step().expect("the apportioned dwelling steps");
    assert_eq!(step.zone_temperatures_c.len(), 3);
}

/// Run eight steps of a config and return the observable outputs compared by
/// the normalized one-zone equivalence checks.
fn run_observables(
    config: DwellingConfig,
) -> (
    Vec<hares_core::StepResult>,
    Option<hares_core::RunMetrics>,
    hares_core::ResolvedModel,
    Vec<arrow::record_batch::RecordBatch>,
) {
    use hares_core::Dwelling;
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let mut steps = Vec::new();
    for _ in 0..8 {
        steps.push(dwelling.step().expect("the step runs"));
    }
    let resolved = dwelling.resolved_model().clone();
    let run = dwelling.finish().expect("the run finishes");
    let batches = run
        .reports
        .iter()
        .flat_map(|report| report.batches().iter().cloned())
        .collect();
    (steps, run.metrics.clone(), resolved, batches)
}

fn assert_same_observables(
    label: &str,
    legacy: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
    candidate: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
) {
    assert_eq!(
        legacy.2.zones, candidate.2.zones,
        "{label}: resolved zone labels/geometry differ"
    );
    assert_eq!(
        legacy.2.equipment, candidate.2.equipment,
        "{label}: resolved capacities/parameters differ"
    );
    assert_eq!(
        legacy.2.boundaries, candidate.2.boundaries,
        "{label}: resolved boundaries differ"
    );
    assert_eq!(legacy.0, candidate.0, "{label}: step results differ");
    assert_eq!(legacy.1, candidate.1, "{label}: metrics differ");
    assert_eq!(legacy.3, candidate.3, "{label}: report batches differ");
}

#[test]
fn normalized_one_zone_hpxml_zones_and_manifest_match_legacy_bit_for_bit() {
    let base = cz2a_config(8 * 900, 900, None);
    let legacy_xml = std::fs::read_to_string(match &base.hpxml {
        InputSource::Path(path) => path,
        other => panic!("fixture is a path: {other:?}"),
    })
    .expect("fixture reads");

    let zones_xml = legacy_xml.replacen(
        "<Enclosure>",
        r#"<Zones>
        <Zone>
          <SystemIdentifier id="living"/>
          <ZoneName>Living</ZoneName>
          <ZoneType>conditioned</ZoneType>
          <Spaces>
            <Space>
              <SystemIdentifier id="SpaceLiving"/>
              <SpaceName>Living</SpaceName>
              <FloorArea>1200.0</FloorArea>
              <Volume>9600.0</Volume>
              <CeilingHeight>8.0</CeilingHeight>
            </Space>
          </Spaces>
        </Zone>
      </Zones>
      <Enclosure>"#,
        1,
    );
    assert_ne!(zones_xml, legacy_xml, "the fixture carries an Enclosure");
    let zones_xml = zones_xml
        .replace(
            "<SystemIdentifier id='HeatingSystem1'/>",
            "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='CoolingSystem1'/>",
            "<SystemIdentifier id='CoolingSystem1'/><AttachedToZone idref=\"living\"/>",
        );
    let mut zones_config = cz2a_config(8 * 900, 900, None);
    zones_config.hpxml = InputSource::Text(std::sync::Arc::from(zones_xml));
    let parsed_zones_building = match &zones_config.hpxml {
        InputSource::Text(text) => {
            hares_input::hpxml::parse_hpxml_str(text).expect("the one-zone <Zones> fixture parses")
        }
        other => panic!("fixture is text: {other:?}"),
    };
    assert!(!parsed_zones_building.is_multi_zone());
    assert_eq!(
        parsed_zones_building.zones[0].key.as_str(),
        "conditioned",
        "an equivalent one-zone declaration normalizes to the legacy key"
    );

    let mut manifest_config = cz2a_config(8 * 900, 900, None);
    manifest_config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 111.483648
volume_m3 = 271.84176

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[zone_loads]]
load = "TV"
zone_key = "living"
"#,
    )));

    let legacy = run_observables(base);
    let zones = run_observables(zones_config);
    let manifest = run_observables(manifest_config);
    assert_same_observables("HPXML <Zones>/<Spaces>", &legacy, &zones);
    assert_same_observables("equivalent one-zone ZoneManifest", &legacy, &manifest);
}

fn synthetic_toml(manifest_prefix: &str) -> String {
    format!(
        r#"{manifest_prefix}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 14400
time_res = 3600
master_seed = 0
metrics = true

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"#
    )
}

#[test]
fn normalized_one_zone_manifest_applies_zone_setpoints() {
    use hares_core::Dwelling;
    let config = |heating_setpoint_c: f64| {
        let mut config = cz2a_config(8 * 900, 900, None);
        config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
            r#"
schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
heating_setpoint_c = {heating_setpoint_c}
cooling_setpoint_c = 26.5
"#
        ))));
        config
    };
    let model = hares_core::DwellingBlueprint::from_config(config(19.25))
        .expect("the one-zone manifest builds")
        .validate()
        .expect("the one-zone manifest validates");
    let furnace = model
        .equipment
        .iter()
        .find(|equipment| equipment.name == "Gas Furnace")
        .expect("the furnace resolves");
    assert_eq!(
        furnace.heating_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 19.25 })
    );
    let cooling = model
        .equipment
        .iter()
        .find(|equipment| equipment.name == "Air Conditioner")
        .expect("the air conditioner resolves");
    assert_eq!(
        cooling.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 26.5 })
    );

    let run_heating = |heating_setpoint_c: f64| {
        let mut dwelling =
            Dwelling::from_config(config(heating_setpoint_c)).expect("the dwelling builds");
        for _ in 0..8 {
            dwelling.step().expect("the heating step runs");
        }
        dwelling.latest_env().zones[0].temperature_c
    };
    let lower_setpoint = run_heating(19.25);
    let higher_setpoint = run_heating(21.0);
    assert!(
        lower_setpoint < higher_setpoint - 1e-6,
        "the runtime furnace must follow the manifest setpoint: {lower_setpoint} vs {higher_setpoint}"
    );
}

#[test]
fn manifest_binding_setpoints_override_zone_defaults_for_hvac_only() {
    use hares_core::DwellingBlueprint;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = manifest
        .replace(
            "[[hvac_bindings]]\nequipment = \"HeatingSystem1\"\nzone_key = \"living\"",
            "[[hvac_bindings]]\nequipment = \"HeatingSystem1\"\nzone_key = \"living\"\nheating_setpoint_c = 18.5",
        )
        .replace(
            "[[hvac_bindings]]\nequipment = \"CoolingSystem1\"\nzone_key = \"living\"",
            "[[hvac_bindings]]\nequipment = \"CoolingSystem1\"\nzone_key = \"living\"\ncooling_setpoint_c = 25.5",
        );
    assert_ne!(
        edited.as_str(),
        manifest.as_ref(),
        "both binding overrides landed"
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let model = DwellingBlueprint::from_config(config)
        .expect("the manifest-bound blueprint builds")
        .validate()
        .expect("the manifest-bound blueprint validates");
    let furnace = model
        .equipment
        .iter()
        .find(|entry| entry.name == "Gas Furnace")
        .expect("the furnace resolves");
    assert_eq!(
        furnace.heating_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 18.5 }),
        "the binding's heating setpoint must win over the zone default"
    );
    assert_eq!(
        furnace.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 27.0 }),
        "the unset cooling axis falls back to the zone default"
    );
    let ac = model
        .equipment
        .iter()
        .find(|entry| entry.name == "Air Conditioner")
        .expect("the air conditioner resolves");
    assert_eq!(
        ac.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 25.5 }),
        "the binding's cooling setpoint must win over the zone default"
    );
    for entry in model
        .equipment
        .iter()
        .filter(|entry| !matches!(entry.name.as_str(), "Gas Furnace" | "Air Conditioner"))
    {
        assert!(
            entry.heating_setpoint.is_none() && entry.cooling_setpoint.is_none(),
            "non-HVAC equipment '{}' must not carry HVAC setpoint metadata: {:?}",
            entry.name,
            (
                entry.heating_setpoint.as_ref(),
                entry.cooling_setpoint.as_ref()
            )
        );
    }
}

#[test]
fn manifest_binding_setpoints_reject_non_hvac_equipment() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let manifest = two_conditioned_manifest("").replace(
        "equipment = \"WholeVentilationFan\"\nzone_key = \"living\"",
        "equipment = \"WholeVentilationFan\"\nzone_key = \"living\"\nheating_setpoint_c = 20.0",
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("setpoints on a non-HVAC manifest binding must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("setpoints") && message.contains("non-HVAC"),
        "the error names the invalid setpoint binding: {message}"
    );
}

#[test]
fn manifest_rejects_ambiguous_flat_and_nested_zone_setpoints() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = manifest.replace(
        "heating_setpoint_c = 20.0",
        "heating_setpoint_c = 20.0\nsetpoints = { heating_c = 21.0 }",
    );
    assert_ne!(
        edited.as_str(),
        manifest.as_ref(),
        "the duplicate setpoint declaration landed"
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("ambiguous flat and nested setpoints must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("heating_setpoint_c")
            && message.contains("setpoints.heating_c")
            && message.contains("not both"),
        "the error names both conflicting declarations: {message}"
    );
}

#[test]
fn normalized_one_zone_synthetic_toml_matches_legacy_bit_for_bit() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_path = dir.path().join("legacy.toml");
    std::fs::write(&legacy_path, synthetic_toml("")).expect("write legacy toml");
    let manifest_path = dir.path().join("zones.toml");
    std::fs::write(
        &manifest_path,
        synthetic_toml(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 48.0
volume_m3 = 129.6
"#,
        ),
    )
    .expect("write zones toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("synthetic dwelling builds");
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(dwelling.step().expect("synthetic step runs"));
        }
        let resolved = dwelling.resolved_model().clone();
        let run = dwelling.finish().expect("synthetic run finishes");
        (
            steps,
            run.metrics.clone(),
            resolved,
            run.reports
                .iter()
                .flat_map(|report| report.batches().iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let legacy = run(&legacy_path);
    let candidate = run(&manifest_path);
    assert_same_observables("one-zone SyntheticTomlConfig", &legacy, &candidate);
}

#[test]
fn synthetic_multi_zone_toml_partitions_and_doorways_step() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multizone.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 36.0
volume_m3 = 97.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.75

[[occupancy]]
zone_key = "sunroom"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 14400
time_res = 3600
master_seed = 0
metrics = true

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"#,
    )
    .expect("write multi-zone toml");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("synthetic multi-zone builds");
    assert_eq!(dwelling.resolved_model().zones.len(), 2);
    let mut exchange_seen = false;
    for _ in 0..4 {
        let step = dwelling.step().expect("multi-zone synthetic step runs");
        assert_eq!(step.zone_temperatures_c.len(), 2);
        if let Some(thermal) = dwelling.latest_env().domains.thermal.get()
            && thermal
                .interzone_exchanges
                .iter()
                .any(|exchange| exchange.connection_id == "living-sunroom")
        {
            exchange_seen = true;
        }
    }
    assert!(
        exchange_seen,
        "the doorway publishes its inter-zone exchange"
    );
    let living = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("living zone");
    let sunroom = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone");
    assert!(
        (living.temperature_c - sunroom.temperature_c).abs() > 1e-6,
        "the declared partition and doorway couple the zones"
    );
}

fn synthetic_two_zone_toml(
    manifest_before_tables: &str,
    ventilation_table: &str,
    boundaries: &str,
) -> String {
    format!(
        r#"{manifest_before_tables}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 7200
time_res = 3600
master_seed = 0

[schedule]
occupants_present = false

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.0
{ventilation_table}
{boundaries}
"#
    )
}

const TWO_ZONE_MANIFEST_ZONES: &str = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 36.0
volume_m3 = 97.2

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65
"#;

#[test]
fn multi_zone_unbound_hvac_and_zero_exterior_basis_leakage_fail_closed() {
    use hares_core::{Dwelling, DwellingBlueprint};
    // Two conditioned zones with no manifest hvac_bindings fail closed.
    let mut unbound_hvac = cz2a_config(3600, 900, None);
    unbound_hvac.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
[[zones]]
key = "bedroom"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
"#,
    )));
    let err = DwellingBlueprint::from_config(unbound_hvac)
        .err()
        .expect("unbound multi-zone HVAC must fail closed");
    assert!(
        err.to_string().contains("explicit zone binding"),
        "the error names the missing binding: {err}"
    );

    // Positive leakage with no outdoor-facing envelope area fails closed.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("no_exposure.toml");
    std::fs::write(
        &path,
        synthetic_two_zone_toml(
            TWO_ZONE_MANIFEST_ZONES,
            "",
            r#"
[[boundaries]]
id = "wall-internal"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"

[[boundaries]]
id = "roof-internal"
boundary_type = "Roof"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"

[[boundaries]]
id = "floor-internal"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"
"#,
        )
        .replace("[infiltration]\nach = 0.0", "[infiltration]\nach = 0.5"),
    )
    .expect("write no-exposure toml");
    let err = Dwelling::from_toml_config(&path)
        .err()
        .expect("positive leakage with zero exterior exposure must fail closed");
    assert!(
        err.to_string().contains("outdoor-facing envelope area"),
        "the error names the zero exterior basis: {err}"
    );
}

#[test]
fn per_zone_scheduled_mechanical_ventilation_acts_on_the_declared_zone() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let manifest_with_vent = TWO_ZONE_MANIFEST_ZONES.replace(
        "volume_m3 = 32.4",
        "volume_m3 = 32.4\nventilation_schedule_column = \"ventilation_flow_m3_s\"",
    );
    let without_path = dir.path().join("without.toml");
    let with_path = dir.path().join("with.toml");
    std::fs::write(
        &without_path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write control toml");
    std::fs::write(
        &with_path,
        synthetic_two_zone_toml(&manifest_with_vent, &ventilation, ""),
    )
    .expect("write ventilated toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("dwelling builds");
        dwelling.step().expect("step runs");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let without = run(&without_path);
    let with = run(&with_path);
    assert!(
        (without - with).abs() > 1e-6,
        "the per-zone schedule changes the sunroom temperature: {without} vs {with}"
    );
}

#[test]
fn manifest_occupancy_shares_deposit_gains_in_their_declared_zones() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = |living_share: f64, sunroom_share: f64| {
        format!(
            "{}\n[[occupancy]]\nzone_key = \"living\"\nshare = {living_share}\n[[occupancy]]\nzone_key = \"sunroom\"\nshare = {sunroom_share}\n",
            TWO_ZONE_MANIFEST_ZONES
        )
    };
    let path = |name: &str, body: String| {
        let path = dir.path().join(name);
        let toml = synthetic_two_zone_toml(&body, "", "")
            .replace("occupants_present = false", "occupants_present = true");
        std::fs::write(&path, toml).expect("write toml");
        path
    };
    let living_only = path("living.toml", manifest(1.0, 0.0));
    let shared = path("shared.toml", manifest(0.5, 0.5));
    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("dwelling builds");
        dwelling.step().expect("step runs");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let living_only_temp = run(&living_only);
    let shared_temp = run(&shared);
    assert!(
        shared_temp > living_only_temp + 1e-6,
        "the sunroom occupancy share warms the sunroom: {living_only_temp} vs {shared_temp}"
    );
}

#[test]
fn manifest_zone_load_binding_routes_a_load_to_its_declared_zone() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = r#"schema_version = 1
internal_gains_w = 500.0
internal_gains_constant = true
internal_gains_sensible_fraction = 1.0

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 64.8

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 64.8

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "sunroom"
share = 0.5

[[zone_loads]]
load = "Plug Loads"
zone_key = "sunroom"
"#;
    let toml = format!(
        "{manifest}
[simulation]
start_time = \"2024-01-01T00:00:00-07:00\"
duration = 7200
time_res = 3600
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = \"IdealHVAC\"
fuel = \"electricity\"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"
    );
    let run = |target: &str| {
        let path = dir.path().join(format!("zone-load-{target}.toml"));
        let edited = toml.replace(
            "load = \"Plug Loads\"\nzone_key = \"sunroom\"",
            &format!("load = \"Plug Loads\"\nzone_key = \"{target}\""),
        );
        std::fs::write(&path, edited).expect("write toml");
        let mut dwelling = Dwelling::from_toml_config(&path).expect("zone-load dwelling builds");
        dwelling.step().expect("zone-load dwelling steps");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let load_in_living = run("living");
    let load_in_sunroom = run("sunroom");
    assert!(
        load_in_sunroom > load_in_living + 1e-6,
        "moving the plug load into the sunroom must warm the sunroom: {load_in_living} vs {load_in_sunroom}"
    );
}

#[test]
fn manifest_without_zone_setpoints_does_not_discard_hpxml_control() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(text)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let without_setpoints = text
        .replace("heating_setpoint_c = 20.0\n", "")
        .replace("cooling_setpoint_c = 27.0\n", "");
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(without_setpoints)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("an unbound HVACControl without manifest setpoints must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("HVACControl") && message.contains("setpoints"),
        "the error names the unbound control and the missing manifest setpoints: {message}"
    );
}

#[test]
fn manifest_bound_hvac_keeps_its_zone_hpxml_control() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='HVACControl'/>",
        "<SystemIdentifier id='HVACControl'/><AttachedToZone idref=\"living\"/>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let manifest = two_conditioned_manifest("")
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        )
        .replace("heating_setpoint_c = 20.0\n", "")
        .replace("cooling_setpoint_c = 27.0\n", "")
        + "[[occupancy]]\nzone_key = \"living\"\nshare = 0.5\n[[occupancy]]\nzone_key = \"bedroom\"\nshare = 0.5\n";
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let dwelling = Dwelling::from_config(config).expect("the zone-bound control builds");
    let heating = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Gas Furnace")
        .and_then(|equipment| equipment.thermostat_setpoint_state())
        .expect("the furnace exposes its scheduled heating setpoint");
    assert!(
        (heating.scheduled_heating_c.expect("heating setpoint") - (65.0 - 32.0) * 5.0 / 9.0).abs()
            < 1e-9,
        "the deferred furnace must keep the living zone's HPXML heating profile: {heating:?}"
    );
    let cooling = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Air Conditioner")
        .and_then(|equipment| equipment.thermostat_setpoint_state())
        .expect("the air conditioner exposes its scheduled cooling setpoint");
    assert!(
        (cooling.scheduled_cooling_c.expect("cooling setpoint") - (76.0 - 32.0) * 5.0 / 9.0).abs()
            < 1e-9,
        "the deferred cooler must keep the living zone's HPXML cooling profile: {cooling:?}"
    );
}

#[test]
fn manifest_bound_hvac_validates_aggregate_fractions_and_primary_designation() {
    use hares_core::Dwelling;
    let build_err = |xml: String, manifest: String| {
        let mut config = cz2a_config(3600, 900, None);
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
        config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
        Dwelling::from_config(config).err()
    };

    let extra = "[[hvac_bindings]]\nequipment = \"HeatingSystem2\"\nzone_key = \"living\"\n";
    let manifest = two_conditioned_manifest(extra);
    let err = build_err(cz2a_two_furnace_xml("0.6", true), manifest.clone())
        .expect("a 1.2 heating aggregate must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("1.2") && message.contains("FractionHeatLoadServed"),
        "the error names the over-served aggregate: {message}"
    );

    let err = build_err(cz2a_two_furnace_xml("0.4", false), manifest)
        .expect("two furnaces in one zone with no primary designation must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("PrimaryHeatingSystem") && message.contains("primary"),
        "the error names the missing per-zone primary designation: {message}"
    );
}

#[test]
fn conductive_door_link_must_connect_the_doorways_zones() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(text)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = text.replace(
        "open_fraction = 1.0",
        "open_fraction = 1.0\ndoor_id = \"Door1\"",
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("an exterior Door linked to an inter-zone doorway must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Door1") && message.contains("not the doorway's declared zones"),
        "the error names the mismatched door endpoints: {message}"
    );
}

#[test]
fn synthetic_toml_rejects_sidecar_only_floor_area_apportionment() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = TWO_ZONE_MANIFEST_ZONES.replace(
        "schema_version = 1",
        "schema_version = 1\napportion_by_floor_area = true",
    );
    let path = dir.path().join("synthetic-apportion.toml");
    std::fs::write(&path, synthetic_two_zone_toml(&manifest, "", "")).expect("write toml");
    let err = Dwelling::from_toml_config(&path)
        .err()
        .expect("SyntheticTomlConfig must reject apportion_by_floor_area");
    assert!(
        err.to_string().contains("HPXML ZoneManifest sidecar"),
        "the error names the supported surface: {err}"
    );
}

#[test]
fn sidecar_apportionment_rejects_an_already_multi_zone_source() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.hpxml =
        InputSource::Path(project_root().join("tests/fixtures/hpxml/zones_spaces_v42.xml"));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0

[[zones]]
key = "sunroom"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#,
    )));
    let err = Dwelling::from_config(config)
        .err()
        .expect("apportioning an already multi-zone source must fail closed");
    assert!(
        err.to_string().contains("single-zone HPXML source"),
        "the error names the single-zone source restriction: {err}"
    );
}

#[test]
fn apportionment_binds_single_instance_appliances_to_the_conditioned_host_regardless_of_manifest_order()
 {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 37.161216
volume_m3 = 90.613909

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 181.227817
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#,
    )));
    let dwelling = Dwelling::from_config(config).expect("the apportioned dwelling builds");
    let model = dwelling.resolved_model();
    let living = model
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("zone 1 exists");
    assert_eq!(
        living.floor_area_m2,
        Some(74.322432),
        "zone 1 is the conditioned living zone even though the manifest lists sunroom first"
    );
    let water_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == hares_types::EndUse::WATER_HEATING)
        .expect("the fixture carries a water heater");
    assert_eq!(
        water_heater.descriptor().zone,
        Some(hares_types::ZoneId(1)),
        "the single-instance water heater binds to the conditioned host, not the first manifest zone"
    );
}

#[test]
fn attached_non_primary_ventilation_fan_routes_to_declared_zone_and_unbound_fails_closed() {
    use hares_core::Dwelling;
    let run = |target: &str| {
        let mut config = multi_zone_manifest_config();
        let InputSource::Text(text) = &config.hpxml else {
            panic!("helper carries a text HPXML");
        };
        let xml = text.replace(
            "<AttachedToZone idref=\"living\"/>",
            &format!("<AttachedToZone idref=\"{target}\"/>"),
        );
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
        config
    };

    let config = run("sunroom");
    let mut dwelling = Dwelling::from_config(config).expect("attached sunroom fan builds");
    let rated_flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the attached fan registers its flow on the sunroom zone");
    assert!(
        rated_flow > 0.0,
        "the sunroom's registered ventilation flow is positive: {rated_flow}"
    );
    assert!(
        !dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .contains_key(&hares_types::ZoneId(1)),
        "the non-primary fan must not register flow on the primary zone"
    );
    for _ in 0..4 {
        dwelling.step().expect("the attached fan step runs");
    }
    let sunroom_with_fan = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&hares_types::ZoneId(2))
            .copied(),
        Some(rated_flow),
        "the per-step flow propagation keeps targeting the declared zone"
    );

    let config = run("living");
    let mut living_fan = Dwelling::from_config(config).expect("attached living fan builds");
    for _ in 0..4 {
        living_fan.step().expect("the primary fan step runs");
    }
    let sunroom_without_fan = living_fan
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert!(
        (sunroom_with_fan - sunroom_without_fan).abs() > 1e-6,
        "routing the fan to the sunroom changes the sunroom temperature: {sunroom_with_fan} vs {sunroom_without_fan}"
    );

    // An unbound fan in a multi-zone building fails closed.
    let mut unbound = multi_zone_manifest_config();
    unbound.hpxml = InputSource::Path(
        project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    );
    let err = Dwelling::from_config(unbound)
        .err()
        .expect("an unbound multi-zone fan must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Ventilation Fan") && message.contains("explicit zone binding"),
        "the error names the unbound fan: {message}"
    );
}

#[test]
fn primary_zone_and_one_zone_scheduled_ventilation_keep_the_global_column_path() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let with_primary = TWO_ZONE_MANIFEST_ZONES.replace(
        "volume_m3 = 97.2",
        "volume_m3 = 97.2\nventilation_schedule_column = \"ventilation_flow_m3_s\"",
    );
    let without_path = dir.path().join("without-primary.toml");
    let with_path = dir.path().join("with-primary.toml");
    std::fs::write(
        &without_path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write control toml");
    std::fs::write(
        &with_path,
        synthetic_two_zone_toml(&with_primary, &ventilation, ""),
    )
    .expect("write primary-ventilated toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("primary scheduled vent builds");
        for _ in 0..2 {
            dwelling.step().expect("primary scheduled vent steps");
        }
        let temps: Vec<f64> = dwelling
            .latest_env()
            .zones
            .iter()
            .map(|zone| zone.temperature_c)
            .collect();
        let cols = dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_schedule_cols
            .clone();
        (temps, cols)
    };
    let (without_temps, without_cols) = run(&without_path);
    let (with_temps, with_cols) = run(&with_path);
    assert_eq!(
        with_temps, without_temps,
        "the primary zone's global-column declaration must deduplicate to the untouched legacy path"
    );
    assert!(
        with_cols.is_empty(),
        "the primary declaration does not add a duplicate per-zone schedule entry: {with_cols:?}"
    );
    assert!(without_cols.is_empty());

    let manifest = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 48.0
volume_m3 = 129.6
ventilation_schedule_column = "ventilation_flow_m3_s"
"#;
    let legacy_path = dir.path().join("legacy-vent.toml");
    let manifest_path = dir.path().join("normalized-vent.toml");
    std::fs::write(
        &legacy_path,
        format!("{}{}", synthetic_toml(""), ventilation),
    )
    .expect("write legacy scheduled-vent toml");
    std::fs::write(
        &manifest_path,
        format!("{}{}", synthetic_toml(manifest), ventilation),
    )
    .expect("write manifest scheduled-vent toml");
    let run_one = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("synthetic dwelling builds");
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(dwelling.step().expect("synthetic step runs"));
        }
        let resolved = dwelling.resolved_model().clone();
        let run = dwelling.finish().expect("synthetic run finishes");
        (
            steps,
            run.metrics.clone(),
            resolved,
            run.reports
                .iter()
                .flat_map(|report| report.batches().iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let legacy = run_one(&legacy_path);
    let candidate = run_one(&manifest_path);
    assert_same_observables(
        "one-zone SyntheticTomlConfig scheduled ventilation",
        &legacy,
        &candidate,
    );
}

#[test]
fn multi_zone_dehumidifier_binds_and_dehumidifies_its_declared_zone() {
    use hares_core::{Dwelling, DwellingSettings};
    let root = project_root();
    let base_xml = std::fs::read_to_string(
        root.join("tests/fixtures/hpxml/ochre_samples/base-appliances-dehumidifier.xml"),
    )
    .expect("dehumidifier fixture reads");

    let manifest = |target: Option<&str>| {
        let dehumidifier_binding = target
            .map(|zone| {
                format!(
                    "\n[[hvac_bindings]]\nequipment = \"Dehumidifier1\"\nzone_key = \"{zone}\"\n"
                )
            })
            .unwrap_or_default();
        let apportion = if target.is_some() {
            "apportion_by_floor_area = true\n"
        } else {
            ""
        };
        format!(
            r#"schema_version = 1
{apportion}
[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 62.709552
volume_m3 = 152.9109715968
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 62.709552
volume_m3 = 152.9109715968
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[partitions]]
zone_a = "living"
zone_b = "study"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "WaterHeatingSystem1"
zone_key = "living"
{dehumidifier_binding}
[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "study"
share = 0.5
"#
        )
    };
    let config = |target: Option<&str>| DwellingConfig {
        hpxml: InputSource::Text(std::sync::Arc::from(base_xml.clone())),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("tests/fixtures/resstock/2025.1/weather/G4803030_2018.csv"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(
                r#"
start_time = "2018-06-01T00:00:00-05:00"
duration = 7200
time_res = 900
warmup = "disabled"
"#,
            )
            .expect("dehumidifier sim config parses"),
            Some(serde_json::json!({})),
            1,
            None,
        ),
        zone_manifest: Some(InputSource::Text(std::sync::Arc::from(manifest(target)))),
    };

    let run = |target: &str| {
        let mut dwelling =
            Dwelling::from_config(config(Some(target))).expect("dehumidifier dwelling builds");
        let dehumidifier = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().end_use == hares_types::EndUse::DEHUMIDIFIER)
            .unwrap_or_else(|| panic!("the dwelling carries a dehumidifier"));
        let zone = dehumidifier
            .descriptor()
            .zone
            .expect("the dehumidifier resolves its declared zone");
        let name = dehumidifier.descriptor().name.clone();
        let resolved = dwelling.resolved_model();
        let dehumidifier_entry = resolved
            .equipment
            .iter()
            .find(|entry| entry.name == name)
            .expect("the dehumidifier appears in the resolved model");
        assert_eq!(
            dehumidifier_entry.heating_setpoint, None,
            "a zone setpoint must not attach HVAC heating metadata to the dehumidifier"
        );
        assert_eq!(
            dehumidifier_entry.cooling_setpoint, None,
            "a zone setpoint must not attach HVAC cooling metadata to the dehumidifier"
        );
        let water_heater_entry = resolved
            .equipment
            .iter()
            .find(|entry| entry.end_use == hares_types::EndUse::WATER_HEATING)
            .expect("the fixture water heater appears in the resolved model");
        assert_eq!(
            water_heater_entry.heating_setpoint, None,
            "a zone setpoint must not attach HVAC heating metadata to a water heater"
        );
        assert_eq!(
            water_heater_entry.cooling_setpoint, None,
            "a zone setpoint must not attach HVAC cooling metadata to a water heater"
        );
        dwelling.apply_control(
            &name,
            hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Cooling,
            },
        );
        for _ in 0..8 {
            dwelling.step().expect("the dehumidifier step runs");
        }
        let w_living = dwelling
            .humidity_solver
            .humidity_ratio(hares_types::ZoneId(1));
        let w_study = dwelling
            .humidity_solver
            .humidity_ratio(hares_types::ZoneId(2));
        (zone, (w_living, w_study))
    };

    let (living_zone, (living_living, living_study)) = run("living");
    assert_eq!(living_zone, hares_types::ZoneId(1));
    let (study_zone, (study_living, study_study)) = run("study");
    assert_eq!(study_zone, hares_types::ZoneId(2));
    assert!(
        living_living < study_living - 1e-6,
        "the living-bound dehumidifier dries the living zone: {living_living} vs {study_living}"
    );
    assert!(
        study_study < living_study - 1e-6,
        "the study-bound dehumidifier dries the study zone: {study_study} vs {living_study}"
    );

    let err = Dwelling::from_config(config(None))
        .err()
        .expect("an unbound multi-zone dehumidifier must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Dehumidifier") && message.contains("explicit zone binding"),
        "the error names the unbound dehumidifier: {message}"
    );
}

#[test]
fn one_zone_declarations_preserve_explicit_space_volume() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<Enclosure>",
        r#"<Zones>
  <Zone>
    <SystemIdentifier id="custom_living"/>
    <ZoneType>conditioned</ZoneType>
    <Spaces>
      <Space>
        <SystemIdentifier id="custom_space"/>
        <FloorArea units="m2">111.483648</FloorArea>
        <Volume units="m3">333.0</Volume>
      </Space>
    </Spaces>
  </Zone>
</Zones>
<Enclosure>"#,
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let dwelling = Dwelling::from_config(config).expect("the one-zone declaration builds");
    let zone = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the conditioned zone resolves");
    assert_eq!(
        zone.volume_m3, 333.0,
        "the standard Space/Volume must not be replaced by the legacy building-average volume"
    );

    let mut manifest_config = cz2a_config(3600, 900, None);
    manifest_config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 333.0
"#,
    )));
    let dwelling =
        Dwelling::from_config(manifest_config).expect("the one-zone sidecar declaration builds");
    let zone = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the sidecar conditioned zone resolves");
    assert_eq!(
        zone.volume_m3, 333.0,
        "sidecar identity normalization must preserve explicit volume too"
    );
}

#[test]
fn one_zone_manifest_preserves_attached_hpxml_zone_references() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text()
        .replace(
            "<SystemIdentifier id='HeatingSystem1'/>",
            "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='CoolingSystem1'/>",
            "<SystemIdentifier id='CoolingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='WholeVentilationFan'/>",
            "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
        );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
"#,
    )));
    let dwelling = Dwelling::from_config(config)
        .expect("one-zone normalization must preserve HPXML references to the manifest zone");
    let blueprint = dwelling.blueprint();
    let building = blueprint.inputs().hpxml.building();
    assert!(!building.is_multi_zone());
    assert_eq!(
        building.zones[0].key.as_str(),
        "conditioned",
        "the resolved building normalizes to the legacy conditioned key"
    );
    let manifest = blueprint
        .zone_manifest()
        .expect("the normalized manifest stays attached to the blueprint");
    assert_eq!(
        manifest.zones[0].key.as_str(),
        "conditioned",
        "the retained manifest normalizes with the building"
    );

    let mut dangling = cz2a_config(3600, 900, None);
    dangling.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_xml_text().replace(
        "<SystemIdentifier id='HeatingSystem1'/>",
        "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"nowhere\"/>",
    )));
    dangling.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
"#,
    )));
    let err = Dwelling::from_config(dangling)
        .err()
        .expect("an arbitrary dangling AttachedToZone must still fail closed");
    assert!(
        err.to_string().contains("matches no declared zone"),
        "the dangling reference names the unresolved id: {err}"
    );
}

#[test]
fn manifest_binds_a_ventilation_fan_to_a_floating_zone() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
        "<SystemIdentifier id='WholeVentilationFan'/>",
    )));
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        "{manifest}\n[[hvac_bindings]]\nequipment = \"WholeVentilationFan\"\nzone_key = \"sunroom\"\n"
    ))));
    let dwelling = Dwelling::from_config(config).expect("a fan may serve a floating indoor zone");
    let flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the sidecar routes the fan to the sunroom");
    assert!(flow > 0.0);

    let mut invalid = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &invalid.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    invalid.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest.replace(
        "equipment = \"HeatingSystem1\"\nzone_key = \"living\"",
        "equipment = \"HeatingSystem1\"\nzone_key = \"sunroom\"",
    ))));
    let err = Dwelling::from_config(invalid)
        .err()
        .expect("space-conditioning equipment still requires a conditioned zone");
    assert!(
        err.to_string().contains("conditioned zone"),
        "the error names the conditioned-zone rule: {err}"
    );
}

#[test]
fn manifest_bindings_reject_ambiguous_and_duplicate_resolved_equipment() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_two_furnace_xml("0.4", true)));
    let manifest = two_conditioned_manifest("")
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        )
        .replace(
            "equipment = \"HeatingSystem1\"",
            "equipment = \"Gas Furnace\"",
        );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("a class name matching two furnaces is not an explicit equipment binding");
    assert!(
        err.to_string().contains("ambiguous"),
        "the error names the ambiguous binding: {err}"
    );

    let mut duplicate = cz2a_config(3600, 900, None);
    let manifest = two_conditioned_manifest(
        "[[hvac_bindings]]\nequipment = \"Gas Furnace\"\nzone_key = \"bedroom\"\n",
    )
    .replace(
        "schema_version = 1",
        "schema_version = 1\napportion_by_floor_area = true",
    );
    duplicate.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(duplicate)
        .err()
        .expect("a system-id row and a class-name row must not rebind the same furnace");
    assert!(
        err.to_string().contains("duplicates a binding"),
        "the error names the duplicate resolved binding: {err}"
    );
}
