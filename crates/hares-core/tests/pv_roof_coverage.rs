//! PV roof attachment and coverage, read from the typed `PvConfig`:
//! the roof a PV attaches to is matched by the orientation the envelope
//! already registered for that roof's solar gains, the coverage the
//! environment scales is the attached capacity's collector area over the
//! roof's area, and every failure names its inputs.

use hares_core::{COLLECTOR_AREA_PER_W, Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::pv::PvArraySpec;
use hares_equipment::{EquipmentConfig, EquipmentRegistry, PvConfig};
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_physics::solar::{
    SkyIrradiance, SunPosition, SurfaceOrientation, perez_tilted_irradiance,
};
use serde_json::json;
use std::path::PathBuf;

mod common;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config() -> hares_input::SimulationConfig {
    hares_input::SimulationConfig::from_toml(
        r#"
start_time = "2023-06-01T00:00:00-07:00"
duration = 21600
time_res = 900
"#,
    )
    .expect("the sim config parses")
}

/// Build the base-pv sample's dwelling from the given HPXML text: the file
/// is written into a per-test temp directory that lives only for the build,
/// so tests editing the document (the roof's azimuth, a system's tilt or
/// capacity) never share a file and the system temp directory is left clean.
fn base_pv_dwelling(name: &str, xml: &str) -> Result<Dwelling, hares_types::HaresError> {
    base_pv_dwelling_with_config(name, xml, sim_config())
}

fn base_pv_dwelling_with_overrides(
    name: &str,
    xml: &str,
    overrides: serde_json::Value,
) -> Result<Dwelling, hares_types::HaresError> {
    base_pv_dwelling_full(name, xml, sim_config(), overrides)
}

fn base_pv_dwelling_with_config(
    name: &str,
    xml: &str,
    sim_config: hares_input::SimulationConfig,
) -> Result<Dwelling, hares_types::HaresError> {
    base_pv_dwelling_full(name, xml, sim_config, json!({}))
}

fn base_pv_dwelling_full(
    name: &str,
    xml: &str,
    sim_config: hares_input::SimulationConfig,
    overrides: serde_json::Value,
) -> Result<Dwelling, hares_types::HaresError> {
    let root = repo_root();
    let dir = tempfile::tempdir().expect("temp dir for the edited base-pv.xml");
    let path = dir.path().join(format!("{name}.xml"));
    std::fs::write(&path, xml).expect("write the edited base-pv.xml");
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(path),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, Some(overrides), 1, None),
        zone_manifest: None,
    })
}

fn base_pv_xml() -> String {
    let root = repo_root();
    std::fs::read_to_string(root.join("tests/fixtures/hpxml/ochre_samples/base-pv.xml"))
        .expect("base-pv.xml reads")
}

fn roof_attached_pv(capacity_w: f64, roof_id: u32) -> EquipmentConfig {
    roof_attached_pv_at_orientation(capacity_w, roof_id, 20.0, 180.0)
}

/// A multi-array PV whose two arrays both attach to `roof_id`, for the
/// runtime `pv_roof_attachments` reconciliation path.
fn multi_array_pv(capacities: [f64; 2], roof_id: u32) -> EquipmentConfig {
    let array = |capacity_w: f64| PvArraySpec {
        capacity_w,
        tilt_deg: Some(20.0),
        azimuth_deg: Some(180.0),
        module_type: None,
        noct_c: None,
        array_type: None,
        sam_lut_path: None,
        attached_boundary_id: Some(roof_id),
        shading: None,
        iam: None,
        bifacial: None,
    };
    EquipmentConfig::from_typed(
        "PV Multi".to_string(),
        "PV".to_string(),
        PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w: capacities.iter().sum(),
            tilt_deg: None,
            azimuth_deg: None,
            mount_location: hares_equipment::PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            inverter_capacity_va: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: Some(vec![array(capacities[0]), array(capacities[1])]),
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        },
    )
    .expect("the typed multi-array PV config builds")
}

fn roof_attached_pv_at_orientation(
    capacity_w: f64,
    roof_id: u32,
    tilt_deg: f64,
    azimuth_deg: f64,
) -> EquipmentConfig {
    roof_attached_pv_named("PV #1", capacity_w, roof_id, tilt_deg, azimuth_deg)
}

fn roof_attached_pv_named(
    name: &str,
    capacity_w: f64,
    roof_id: u32,
    tilt_deg: f64,
    azimuth_deg: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "PV".to_string(),
        PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w,
            tilt_deg: Some(tilt_deg),
            azimuth_deg: Some(azimuth_deg),
            mount_location: hares_equipment::PvMountLocation::Roof,
            attached_boundary_id: Some(roof_id),
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            inverter_capacity_va: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: None,
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        },
    )
    .expect("the typed PV config builds")
}

/// The base-pv sample's roof in the environment's registered geometry: the
/// one omnidirectional surface pitched like the roof (the envelope
/// registers a roof with no azimuth as omnidirectional; walls are tilt 90).
fn omni_roof(dwelling: &Dwelling) -> hares_core::environment::SurfaceGeometry {
    pitched_roof(dwelling)
        .find(|s| s.omni_directional)
        .cloned()
        .expect("the sample's roof is registered omnidirectional")
}

/// The registered surfaces pitched like the sample's roof (tilt
/// `atan(6 / 12)` from its `<Pitch>6.0</Pitch>`): the roof among them,
/// walls being tilt 90.
fn pitched_roof(
    dwelling: &Dwelling,
) -> impl Iterator<Item = &hares_core::environment::SurfaceGeometry> {
    let roof_tilt = (6.0_f64 / 12.0).atan().to_degrees();
    dwelling
        .environment
        .surface_geometry()
        .iter()
        .filter(move |s| s.area_m2 > 50.0 && (s.tilt_deg - roof_tilt).abs() < 1.0)
}

/// Every warning the build raised, construction-time warnings included.
fn build_warnings(dwelling: &mut Dwelling) -> Vec<String> {
    let mut messages: Vec<String> = dwelling
        .warnings
        .run_record()
        .0
        .iter()
        .map(|w| w.message.clone())
        .collect();
    messages.extend(dwelling.take_warnings().iter().map(|w| w.message.clone()));
    messages
}

/// `base-pv.xml`, whose single roof carries no azimuth: both arrays
/// (tilt 20° against the roof's 26.6°) attach to the roof through their
/// typed config, no warning names either, and the environment's coverage
/// of the roof's surface equals both capacities' collector area over the
/// roof's area.
#[test]
fn hpxml_pv_registers_roof_coverage() {
    let dwelling = base_pv_dwelling("omni", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let expected =
        4000.0 * COLLECTOR_AREA_PER_W / roof.area_m2 + 1500.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    let coverage = dwelling.environment.pv_roof_coverage(roof.surface_id);
    assert_eq!(
        coverage,
        Some(expected),
        "both arrays' collector area must cover the roof: surface {} area {} m²",
        roof.surface_id,
        roof.area_m2
    );
}

#[test]
fn removing_pv_releases_its_roof_coverage() {
    let mut dwelling = base_pv_dwelling("remove", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let remaining = 1500.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert!(
        dwelling.environment.pv_roof_coverage(roof.surface_id) > Some(remaining),
        "both assembled arrays initially cover the roof"
    );

    dwelling
        .remove_equipment("PV #1")
        .expect("the first assembled panel is removed");

    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(remaining),
        "only the surviving array's collector area still shades the roof"
    );
}

/// Re-adding the removed panel must restore a usable irradiance surface,
/// not just its roster entry and roof coverage.
#[test]
fn readding_removed_pv_restores_irradiance_surface() {
    let mut dwelling = base_pv_dwelling("readd", &base_pv_xml()).expect("the dwelling builds");
    let removed = dwelling
        .remove_equipment("PV #1")
        .expect("the panel removes");
    let orientations = removed.pv_orientations();
    assert!(
        !orientations.is_empty(),
        "the assembled panel has an orientation"
    );
    let registered = |dwelling: &Dwelling, surface_id: u32| {
        dwelling
            .environment
            .surface_geometry()
            .iter()
            .find(|surface| surface.surface_id == surface_id)
            .cloned()
    };
    assert!(
        orientations
            .iter()
            .all(|orientation| registered(&dwelling, orientation.surface_id).is_none()),
        "the removal drops the panel's irradiance surface"
    );

    dwelling
        .add_equipment(removed)
        .expect("the removed panel can join again");
    for orientation in &orientations {
        let surface = registered(&dwelling, orientation.surface_id)
            .expect("the re-added panel's irradiance surface registers again");
        assert_eq!(
            (surface.tilt_deg, surface.azimuth_deg),
            (orientation.tilt_deg, orientation.azimuth_deg),
            "the restored surface carries the panel's own orientation, so it \
             computes the orientation's irradiance"
        );
    }
    dwelling
        .step()
        .expect("the re-added panel must find its irradiance surface");
}

/// Clearing the roster leaves no panel to shade the roof: the coverage
/// entry drops out rather than surviving the equipment that produced it.
#[test]
fn clearing_pv_releases_its_roof_coverage() {
    let mut dwelling = base_pv_dwelling("clear", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    assert!(
        dwelling
            .environment
            .pv_roof_coverage(roof.surface_id)
            .is_some(),
        "the assembled arrays cover the roof"
    );

    let removed_surface_ids: Vec<u32> = dwelling
        .equipment()
        .iter()
        .flat_map(|equipment| equipment.pv_orientations())
        .map(|orientation| orientation.surface_id)
        .collect();
    dwelling.clear_equipment().expect("the roster clears");

    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        None,
        "no panel remains, so the roof carries no shading"
    );
    dwelling.step().expect("the cleared dwelling steps");
    assert_published_surfaces_match_registration(&dwelling);
    assert!(
        dwelling
            .latest_env()
            .weather
            .solar_irradiance
            .iter()
            .all(|irr| !removed_surface_ids.contains(&irr.surface_id)),
        "clearing the roster must remove every PV row from the published irradiance"
    );
}

/// A replacement is the live panel: its own capacity and attachment, not
/// the evicted array's, decide the roof's shading. The 4,000 W array is
/// swapped for a 1,000 W one on the same roof, so the coverage falls to
/// the replacement plus the surviving 1,500 W array.
#[test]
fn replacing_pv_uses_the_replacement_capacity() {
    let mut dwelling = base_pv_dwelling("replace", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let config = roof_attached_pv(1000.0, roof.surface_id);
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");

    dwelling
        .replace_equipment("PV #1", replacement)
        .expect("the replacement is accepted");

    let expected =
        1000.0 * COLLECTOR_AREA_PER_W / roof.area_m2 + 1500.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected),
        "the replacement's 1,000 W and the surviving 1,500 W array shade the roof"
    );
}

/// A replacement whose orientation changes within one surface-resolution
/// bucket keeps the same surface ID, but its irradiance geometry must still
/// follow the replacement rather than the evicted panel.
#[test]
fn replacing_pv_updates_geometry_when_surface_id_is_unchanged() {
    let mut daylight_config = sim_config();
    daylight_config.start_time = chrono::DateTime::parse_from_rfc3339("2023-06-01T12:00:00-07:00")
        .expect("the daylight start parses");
    let mut dwelling =
        base_pv_dwelling_with_config("replace-geometry", &base_pv_xml(), daylight_config)
            .expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let old_orientation = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .and_then(|eq| eq.pv_orientations().first().copied())
        .expect("the original panel has an orientation");
    let config = roof_attached_pv_at_orientation(4000.0, roof.surface_id, 21.0, 180.0);
    let new_orientation = config
        .require_typed::<PvConfig>("PV")
        .and_then(|typed| typed.array_orientations("PV #1"))
        .expect("the replacement orientation resolves")
        .first()
        .copied()
        .expect("one array orientation");
    assert_eq!(old_orientation.surface_id, new_orientation.surface_id);
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");

    dwelling
        .replace_equipment("PV #1", replacement)
        .expect("the replacement is accepted");

    let geometry = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| surface.surface_id == new_orientation.surface_id)
        .expect("the live orientation surface remains registered");
    assert_eq!(
        (geometry.tilt_deg, geometry.azimuth_deg),
        (new_orientation.tilt_deg, new_orientation.azimuth_deg),
        "the unchanged ID must not retain the evicted panel's geometry"
    );

    // Geometry read-back alone cannot catch a stale projection plan. A daylight
    // step must publish the replacement's orientation, bit for bit, rather than
    // the evicted panel's.
    dwelling.step().expect("the replacement steps");
    let state = dwelling.latest_env();
    let weather = &state.weather;
    let actual = weather
        .solar_irradiance
        .iter()
        .find(|irr| irr.surface_id == new_orientation.surface_id)
        .expect("the replacement's irradiance is published");
    let sky = SkyIrradiance {
        ghi: weather.ghi_w_m2,
        dni: weather.dni_w_m2,
        dhi: weather.dhi_w_m2,
    };
    let sun = SunPosition {
        zenith_deg: (90.0 - weather.solar_altitude_deg).max(0.0),
        azimuth_deg: weather.solar_azimuth_deg,
        day_of_year: weather.day_of_year as u32,
    };
    let evaluate = |tilt_deg, azimuth_deg| {
        perez_tilted_irradiance(
            new_orientation.surface_id,
            sky,
            sun,
            SurfaceOrientation {
                tilt_deg,
                azimuth_deg,
            },
            weather.ground_albedo,
            dwelling.environment.weather_meta().elevation_m,
        )
    };
    let expected = evaluate(new_orientation.tilt_deg, new_orientation.azimuth_deg);
    let superseded = evaluate(old_orientation.tilt_deg, old_orientation.azimuth_deg);
    assert!(
        expected.direct_w_m2 > 0.0,
        "the comparison needs direct sun"
    );
    assert_ne!(
        expected.direct_w_m2.to_bits(),
        superseded.direct_w_m2.to_bits(),
        "the two orientations must be distinguishable in this fixture"
    );
    assert_eq!(actual.direct_w_m2.to_bits(), expected.direct_w_m2.to_bits());
    assert_eq!(
        actual.diffuse_w_m2.to_bits(),
        expected.diffuse_w_m2.to_bits()
    );
    assert_eq!(
        actual.reflected_w_m2.to_bits(),
        expected.reflected_w_m2.to_bits()
    );
    assert_eq!(
        actual.angle_of_incidence_rad.to_bits(),
        expected.angle_of_incidence_rad.to_bits()
    );
}

/// A flat north-facing panel must register its own geometry rather than
/// borrowing an envelope surface with the same numeric ID.
#[test]
fn flat_north_pv_registers_its_own_orientation_geometry() {
    let xml = base_pv_xml()
        .replacen(
            "<ArrayTilt>20.0</ArrayTilt>",
            "<ArrayTilt>0.0</ArrayTilt>",
            1,
        )
        .replacen(
            "<ArrayAzimuth>180</ArrayAzimuth>",
            "<ArrayAzimuth>0.0</ArrayAzimuth>",
            1,
        );
    let dwelling = base_pv_dwelling("flat-north", &xml).expect("a flat north-facing PV builds");
    let orientation = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .and_then(|eq| eq.pv_orientations().first().copied())
        .expect("the flat panel has an orientation");
    let geometry = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| surface.surface_id == orientation.surface_id)
        .expect("the panel's irradiance surface is registered");

    assert_eq!(
        (geometry.tilt_deg, geometry.azimuth_deg),
        (orientation.tilt_deg, orientation.azimuth_deg),
        "the surface the panel reads must carry the panel's flat northern geometry"
    );
}

/// Replacing the last reader of an orientation must refresh irradiance as
/// well as registered geometry: the next step publishes the replacement's
/// surface ID rather than the superseded one.
#[test]
fn replacing_last_pv_orientation_steps_with_live_irradiance() {
    let mut dwelling = base_pv_dwelling("replace-live", &base_pv_xml()).expect("builds");
    dwelling
        .remove_equipment("PV #2")
        .expect("the other reader of the original orientation removes");
    let roof = omni_roof(&dwelling);
    let old_surface_id = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .and_then(|eq| eq.pv_orientations().first().copied())
        .expect("the original panel has an orientation")
        .surface_id;
    let config = roof_attached_pv_at_orientation(4000.0, roof.surface_id, 45.0, 90.0);
    let new_surface_id = config
        .require_typed::<PvConfig>("PV")
        .and_then(|typed| typed.array_orientations("PV #1"))
        .expect("the replacement orientation resolves")[0]
        .surface_id;
    assert_ne!(old_surface_id, new_surface_id);

    let mut init_env = dwelling.latest_env().clone();
    init_env
        .weather
        .solar_irradiance
        .push(hares_types::SurfaceIrradiance {
            surface_id: new_surface_id,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        });
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, &init_env)
        .expect("the replacement initializes with its irradiance placeholder");
    dwelling
        .replace_equipment("PV #1", replacement)
        .expect("the replacement is accepted");

    dwelling
        .step()
        .expect("the replacement must find its irradiance on the next step");
    let irradiance = &dwelling.latest_env().weather.solar_irradiance;
    assert!(
        irradiance.iter().any(|s| s.surface_id == new_surface_id),
        "the live irradiance must carry replacement surface {new_surface_id}"
    );
    assert!(
        irradiance.iter().all(|s| s.surface_id != old_surface_id),
        "superseded surface {old_surface_id} has no live reader"
    );
}

/// A replacement attachment names an envelope boundary, just as assembly
/// requires. An unknown boundary must not be accepted and silently lose
/// the replacement's roof shading.
#[test]
fn replacing_pv_rejects_unknown_roof_attachment() {
    let mut dwelling =
        base_pv_dwelling("replace-unknown-roof", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let original_coverage = dwelling.environment.pv_roof_coverage(roof.surface_id);
    let config = roof_attached_pv(1000.0, u32::MAX);
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");

    let err = dwelling
        .replace_equipment("PV #1", replacement)
        .map(|_| ())
        .expect_err("an unknown roof attachment rejects the replacement");

    assert!(
        err.to_string().contains(&u32::MAX.to_string()),
        "the error names the unknown boundary, got: {err}"
    );
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "PV #1"),
        "the rejected replacement leaves the original panel in place"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        original_coverage,
        "the rejected replacement leaves the original shading unchanged"
    );
}

/// A replacement attachment must name a roof, not merely an existing
/// envelope surface. Accepting a wall would silently apply roof-shading
/// coverage to the wrong physical surface.
#[test]
fn replacing_pv_rejects_non_roof_attachment() {
    let mut dwelling =
        base_pv_dwelling("replace-wall", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let original_coverage = dwelling.environment.pv_roof_coverage(roof.surface_id);
    let wall_id = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| (surface.tilt_deg - 90.0).abs() < 1e-9)
        .expect("the sample carries a vertical wall")
        .surface_id;
    let config = roof_attached_pv(1000.0, wall_id);
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");

    let err = dwelling
        .replace_equipment("PV #1", replacement)
        .map(|_| ())
        .expect_err("a wall attachment rejects the replacement");

    assert!(
        err.to_string().contains("not a roof"),
        "the error names the non-roof attachment, got: {err}"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(wall_id),
        None,
        "a rejected wall attachment must not shade the wall"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        original_coverage,
        "the rejected replacement leaves the original roof shading unchanged"
    );
}

/// A replacement cannot put more collector area on a roof than the roof
/// has. The same over-subscription that assembly rejects must fail before
/// the roster or its existing shading changes.
#[test]
fn replacing_pv_rejects_roof_coverage_above_one() {
    let mut dwelling =
        base_pv_dwelling("replace-over", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let original = dwelling.environment.pv_roof_coverage(roof.surface_id);
    let config = roof_attached_pv(30_000.0, roof.surface_id);
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");

    let err = dwelling
        .replace_equipment("PV #1", replacement)
        .map(|_| ())
        .expect_err("an over-subscribed roof rejects the replacement");

    assert!(
        err.to_string().contains("above its area"),
        "the error names the physical limit, got: {err}"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        original,
        "the rejected replacement leaves the existing shading unchanged"
    );
    let nameplate_w = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .and_then(|eq| {
            eq.resolved_parameters()
                .into_iter()
                .find(|parameter| parameter.name == "nameplate_w")
        })
        .expect("the original PV remains in the roster")
        .value;
    assert_eq!(nameplate_w, 4000.0);
}

/// The same run raises no attachment warning: both arrays attach, so the
/// warning log names neither.
#[test]
fn hpxml_pv_attachment_raises_no_warning() {
    let mut dwelling = base_pv_dwelling("omni-quiet", &base_pv_xml()).expect("builds");
    let warnings = build_warnings(&mut dwelling);
    for pv in ["PV #1", "PV #2"] {
        assert!(
            !warnings
                .iter()
                .any(|m| m.contains(pv) && m.contains("attaches to no roof")),
            "no warning may name {pv} when it attaches: {warnings:?}"
        );
    }
}

/// `base-pv.xml` with `<Azimuth>180</Azimuth>` added to its roof: the
/// 180° array attaches and the roof's coverage equals its capacity's
/// collector area over the roof's area; the 90° array attaches to no
/// roof, and the run's warning log names it with an azimuth difference
/// of 90°.
#[test]
fn pv_on_an_oriented_roof_matches_by_azimuth() {
    let xml = base_pv_xml().replacen(
        "<Pitch>6.0</Pitch>",
        "<Pitch>6.0</Pitch><Azimuth>180</Azimuth>",
        1,
    );
    let mut dwelling = base_pv_dwelling("oriented", &xml).expect("builds");
    let roof = pitched_roof(&dwelling)
        .find(|s| !s.omni_directional)
        .cloned()
        .expect("the oriented roof is registered");
    let expected = 4000.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected),
        "only the 180° array covers the oriented roof"
    );
    let warnings = build_warnings(&mut dwelling);
    assert!(
        warnings
            .iter()
            .any(|m| m.contains("PV #2") && m.contains("90")),
        "the warning must name the unattached array and its 90° azimuth \
         difference, got: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|m| m.contains("PV #1") && m.contains("attaches to no roof")),
        "the 180° array attaches: {warnings:?}"
    );
}

/// `base-pv.xml` with the first PV's `ArrayTilt` removed fails
/// construction naming the PV and the element.
#[test]
fn pv_without_orientation_is_an_assembly_error() {
    let xml = base_pv_xml().replacen("<ArrayTilt>20.0</ArrayTilt>", "", 1);
    let err = base_pv_dwelling("no-tilt", &xml)
        .map(|_| ())
        .expect_err("a PV without ArrayTilt fails construction");
    let message = err.to_string();
    assert!(
        message.contains("ArrayTilt"),
        "the error must name the HPXML element, got: {message}"
    );
    assert!(
        message.contains("PVSystem1"),
        "the error must name the PV, got: {message}"
    );
}

/// `base-pv.xml` with the first PV's `MaxPowerOutput` raised until the two
/// arrays' summed collector area exceeds the roof's fails construction
/// naming the roof, its area and both PVs.
#[test]
fn roof_coverage_above_one_is_an_assembly_error() {
    let xml = base_pv_xml().replacen(
        "<MaxPowerOutput>4000.0</MaxPowerOutput>",
        "<MaxPowerOutput>30000.0</MaxPowerOutput>",
        1,
    );
    let err = base_pv_dwelling("over", &xml)
        .map(|_| ())
        .expect_err("the over-subscribed roof fails construction");
    let message = err.to_string();
    assert!(
        message.contains("Roof1"),
        "the error must name the roof, got: {message}"
    );
    assert!(
        message.contains("PV #1") && message.contains("PV #2"),
        "the error must name both arrays on the roof, got: {message}"
    );
    assert!(
        message.contains("m²"),
        "the error must state the roof's area, got: {message}"
    );
}

/// An unrelated roster change (removing and re-adding a non-PV equipment)
/// runs `install_roster_caches` -> `reconcile_pv_environment`, which
/// re-derives roof shading from the live PV attachments; the assembled
/// coverage must be preserved rather than lost or doubled.
#[test]
fn unrelated_roster_change_preserves_assembled_roof_coverage() {
    let mut dwelling =
        base_pv_dwelling("preserve-coverage", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let before = dwelling
        .environment
        .pv_roof_coverage(roof.surface_id)
        .expect("the assembled arrays cover the roof");
    let unrelated = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .find(|name| name != "PV #1" && name != "PV #2")
        .expect("the base-pv sample carries a non-PV equipment");

    let removed = dwelling
        .remove_equipment(&unrelated)
        .expect("an unrelated equipment removes");
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(before),
        "removing '{unrelated}' must preserve the assembled roof coverage"
    );

    dwelling
        .add_equipment(removed)
        .expect("the unrelated equipment re-adds");
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(before),
        "re-adding '{unrelated}' must preserve the assembled roof coverage"
    );
}

/// A multi-array PV attaches each array to its own roof through the runtime
/// `pv_roof_attachments` path: adding it sums both arrays' collector areas
/// over the roof, and removing it releases exactly that shading.
#[test]
fn multi_array_pv_reconciles_roof_coverage_on_add_and_remove() {
    let mut dwelling =
        base_pv_dwelling("multi-array", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let before = dwelling
        .environment
        .pv_roof_coverage(roof.surface_id)
        .expect("the assembled arrays cover the roof");
    let config = multi_array_pv([1000.0, 2000.0], roof.surface_id);
    let mut pv = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the multi-array PV");
    pv.init(&config, dwelling.latest_env())
        .expect("the multi-array PV initializes against the live environment");
    dwelling
        .add_equipment(pv)
        .expect("the multi-array PV is accepted");

    let added = before
        + 1000.0 * COLLECTOR_AREA_PER_W / roof.area_m2
        + 2000.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(added),
        "both multi-array capacities must shade the roof"
    );

    dwelling
        .remove_equipment("PV Multi")
        .expect("the multi-array PV removes");
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(before),
        "removing the multi-array PV must release exactly its roof shading"
    );
}

/// The published per-surface irradiance mirrors the registered surfaces, in
/// registration order: every roster change rebuilds the on-the-fly projection
/// plan, so a step never publishes a surface the roster no longer implies.
fn assert_published_surfaces_match_registration(dwelling: &Dwelling) {
    let registered: Vec<u32> = dwelling
        .environment
        .surface_geometry()
        .iter()
        .map(|surface| surface.surface_id)
        .collect();
    let published: Vec<u32> = dwelling
        .latest_env()
        .weather
        .solar_irradiance
        .iter()
        .map(|irr| irr.surface_id)
        .collect();
    assert_eq!(
        published, registered,
        "the published irradiance must mirror the registered surfaces, in order"
    );
}

/// A panel that joins publishes its own orientation surface on the next step,
/// and a panel that leaves takes its surface with it: the projection plan
/// follows the live roster through `add_equipment` and `remove_equipment`.
#[test]
fn published_irradiance_follows_the_live_pv_roster() {
    let mut dwelling =
        base_pv_dwelling("roster-irradiance", &base_pv_xml()).expect("the dwelling builds");
    let roof = omni_roof(&dwelling);
    let config = roof_attached_pv_named("PV Added", 1000.0, roof.surface_id, 45.0, 90.0);
    let added_surface_id = config
        .require_typed::<PvConfig>("PV")
        .and_then(|typed| typed.array_orientations("PV Added"))
        .expect("the added orientation resolves")[0]
        .surface_id;
    let mut pv = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the added PV");
    // The panel's initialization reads its orientation surface, which the
    // roster change itself registers: seed the live environment with a
    // placeholder, as the replace path does.
    let mut init_env = dwelling.latest_env().clone();
    init_env
        .weather
        .solar_irradiance
        .push(hares_types::SurfaceIrradiance {
            surface_id: added_surface_id,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        });
    pv.init(&config, &init_env)
        .expect("the added PV initializes against the live environment");

    dwelling.add_equipment(pv).expect("the added PV joins");
    dwelling.step().expect("the dwelling steps");
    assert_published_surfaces_match_registration(&dwelling);
    assert!(
        dwelling
            .latest_env()
            .weather
            .solar_irradiance
            .iter()
            .any(|irr| irr.surface_id == added_surface_id),
        "the added panel's orientation surface {added_surface_id} must be published"
    );

    dwelling
        .remove_equipment("PV Added")
        .expect("the added PV leaves");
    dwelling.step().expect("the dwelling steps");
    assert_published_surfaces_match_registration(&dwelling);
    assert!(
        dwelling
            .latest_env()
            .weather
            .solar_irradiance
            .iter()
            .all(|irr| irr.surface_id != added_surface_id),
        "the departed panel's orientation surface {added_surface_id} must leave the published irradiance"
    );
}

/// The base-battery sample dwelling with the given typed overrides. The
/// sample carries one AC-coupled battery; a `dc_pv` override turns it into
/// a hybrid, so the assembly's surface, attachment and shading work is the
/// hybrid battery's.
fn base_battery_dwelling(overrides: serde_json::Value) -> Dwelling {
    let root = repo_root();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples/base-battery.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config(), Some(overrides), 1, None),
        zone_manifest: None,
    })
    .expect("the base-battery dwelling builds")
}

/// The typed override that turns the sample's battery into a hybrid whose
/// single DC array faces `azimuth_deg` at `tilt_deg`.
fn hybrid_dc_pv_override(capacity_w: f64, tilt_deg: f64, azimuth_deg: f64) -> serde_json::Value {
    json!({
        "Battery": {
            "bms_mode": "\"Manual\"",
            "dc_pv": {
                "capacity_w": capacity_w,
                "tilt_deg": tilt_deg,
                "azimuth_deg": azimuth_deg
            },
            "inverter_ac_limit_w": 5000.0
        }
    })
}

/// The hybrid battery in the dwelling.
fn hybrid_battery(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("the dwelling carries its battery")
        .as_ref()
}

/// A hybrid `Battery`'s single DC array attaches to the sample's roof
/// exactly as a standalone PV does: the roof's registered coverage equals
/// the array's collector area over the roof's area, and the battery's own
/// `pv_roof_attachments` reports the same attachment the coverage derives
/// from.
#[test]
fn hybrid_battery_registers_roof_coverage() {
    let dwelling = base_battery_dwelling(hybrid_dc_pv_override(4000.0, 20.0, 180.0));
    let roof = omni_roof(&dwelling);
    let expected = 4000.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected),
        "the hybrid array's collector area must shade its attached roof"
    );
    assert_eq!(
        hybrid_battery(&dwelling).pv_roof_attachments(),
        vec![(roof.surface_id, 4000.0)],
        "the battery reports the attachment the assembled coverage derives from"
    );
}

/// An `OppositeSurface` bifacial hybrid registers its front and rear
/// irradiance surfaces, exactly as a bifacial standalone PV does, so the
/// DC harvest reads a real Perez row for the rear aperture.
#[test]
fn hybrid_battery_bifacial_registers_front_and_rear_surfaces() {
    let dwelling = base_battery_dwelling(json!({
        "Battery": {
            "bms_mode": "\"Manual\"",
            "dc_pv": {
                "capacity_w": 4000.0,
                "tilt_deg": 20.0,
                "azimuth_deg": 180.0,
                "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}
            },
            "inverter_ac_limit_w": 5000.0
        }
    }));
    let orientations = hybrid_battery(&dwelling).pv_orientations();
    assert_eq!(
        orientations.len(),
        2,
        "a bifacial hybrid publishes its front and opposite rear orientation"
    );
    for orientation in &orientations {
        assert!(
            dwelling
                .environment
                .surface_geometry()
                .iter()
                .any(|s| s.surface_id == orientation.surface_id),
            "assembly registers the hybrid's surface {}",
            orientation.surface_id
        );
    }
}

/// An explicit `dc_pv.attached_boundary_id: null` detaches the hybrid array
/// from every roof: automatic attachment must neither bind it nor warn, and
/// the roof carries no shading for it.
#[test]
fn hybrid_battery_explicit_null_attachment_opts_out_of_auto_attach() {
    let mut dwelling = base_battery_dwelling(json!({
        "Battery": {
            "bms_mode": "\"Manual\"",
            "dc_pv": {
                "capacity_w": 4000.0,
                "tilt_deg": 20.0,
                "azimuth_deg": 180.0,
                "attached_boundary_id": null
            },
            "inverter_ac_limit_w": 5000.0
        }
    }));
    assert!(
        hybrid_battery(&dwelling).pv_roof_attachments().is_empty(),
        "the explicit null detaches the array"
    );
    let roof = omni_roof(&dwelling);
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        None,
        "a detached array shades no roof"
    );
    let warnings = build_warnings(&mut dwelling);
    assert!(
        !warnings.iter().any(|m| m.contains("attaches to no roof")),
        "a caller that named the attachment takes control: no warning: {warnings:?}"
    );
}

/// Removing the hybrid battery releases its roof coverage and its irradiance
/// surfaces, and re-adding it restores both through the dynamic roster path
/// (`pv_orientations` / `pv_roof_attachments` reconciliation).
#[test]
fn hybrid_battery_roster_change_reconciles_roof_coverage() {
    let mut dwelling = base_battery_dwelling(hybrid_dc_pv_override(4000.0, 20.0, 180.0));
    let roof = omni_roof(&dwelling);
    let expected = 4000.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected)
    );

    let removed = dwelling
        .remove_equipment("Battery")
        .expect("the hybrid battery removes");
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        None,
        "the departed battery's array shades no roof"
    );

    dwelling
        .add_equipment(removed)
        .expect("the hybrid battery rejoins");
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected),
        "re-adding the battery restores its array's roof shading"
    );
    assert_eq!(
        hybrid_battery(&dwelling).pv_roof_attachments(),
        vec![(roof.surface_id, 4000.0)],
        "the rejoined battery reports its attachment again"
    );
}

/// A multi-array hybrid carries each array's own attachment on its nested
/// `dc_pv.arrays` rows, exactly as a multi-array standalone PV does: every
/// array's collector area shades the roof it names, and the automatic
/// single-array attachment is skipped.
#[test]
fn multi_array_hybrid_registers_each_arrays_roof_coverage() {
    // The sample's roof boundary id is a fixture constant; read it from an
    // AC build so the override can name it.
    let ac_reference = base_battery_dwelling(json!({"Battery": {"bms_mode": "\"Manual\""}}));
    let roof = omni_roof(&ac_reference);

    let dwelling = base_battery_dwelling(json!({
        "Battery": {
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 0.95,
                    "solar_only_charging": false
                }
            },
            "dc_pv": {
                "capacity_w": 3000.0,
                "arrays": [
                    {
                        "capacity_w": 1000.0,
                        "tilt_deg": 20.0,
                        "azimuth_deg": 180.0,
                        "attached_boundary_id": roof.surface_id
                    },
                    {
                        "capacity_w": 2000.0,
                        "tilt_deg": 20.0,
                        "azimuth_deg": 180.0,
                        "attached_boundary_id": roof.surface_id
                    }
                ]
            },
            "inverter_ac_limit_w": 5000.0
        }
    }));
    let expected = 3000.0 * COLLECTOR_AREA_PER_W / roof.area_m2;
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof.surface_id),
        Some(expected),
        "both hybrid arrays' collector areas must shade their roof"
    );
    assert_eq!(
        hybrid_battery(&dwelling).pv_roof_attachments(),
        vec![(roof.surface_id, 1000.0), (roof.surface_id, 2000.0)],
        "the battery reports each array's attachment"
    );
}

/// The given HPXML with its roofs replaced by the given flat roofs, declared
/// in the given boundary order, each adjacent to `attic - unvented`.
fn flat_roofs_in_xml(xml: &str, roofs: &[(&str, f64)]) -> String {
    let mut block = String::from("<Roofs>");
    for (id, area_ft2) in roofs {
        block.push_str(&format!(
            r#"
          <Roof>
            <SystemIdentifier id='{id}'/>
            <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>
            <Area>{area_ft2}</Area>
            <RoofType>asphalt or fiberglass shingles</RoofType>
            <SolarAbsorptance>0.7</SolarAbsorptance>
            <Emittance>0.92</Emittance>
            <Pitch>0.0</Pitch>
            <RadiantBarrier>false</RadiantBarrier>
            <Insulation>
              <SystemIdentifier id='{id}Insulation'/>
              <AssemblyEffectiveRValue>2.3</AssemblyEffectiveRValue>
            </Insulation>
          </Roof>"#
        ));
    }
    block.push_str("\n        </Roofs>");
    let start = xml.find("<Roofs>").expect("the HPXML declares Roofs");
    let end = xml.find("</Roofs>").expect("the HPXML closes Roofs") + "</Roofs>".len();
    // The attic's `<AttachedToRoof idref='Roof1'/>` is left as the sample
    // wrote it: a roof joins the attic through its own `<InteriorAdjacentTo>`,
    // so the second roof needs no attic reference and the sample's single
    // reference stays valid.
    format!("{}{}{}", &xml[..start], block, &xml[end..])
}

/// The sample `base-pv.xml` with its single roof replaced by the given flat
/// roofs.
fn flat_roofs_xml(roofs: &[(&str, f64)]) -> String {
    flat_roofs_in_xml(&base_pv_xml(), roofs)
}

/// The given XML with its `<Photovoltaics>` block replaced by one
/// roof-mounted system per `(capacity_w, tilt_deg, azimuth_deg)` entry,
/// numbered `PVSystem1`, `PVSystem2`, ... in declaration order.
fn photovoltaics_xml(xml: &str, systems: &[(f64, f64, f64)]) -> String {
    let mut block = String::from("<Photovoltaics>");
    for (i, (capacity_w, tilt_deg, azimuth_deg)) in systems.iter().enumerate() {
        let id = i + 1;
        block.push_str(&format!(
            r#"
          <PVSystem>
            <SystemIdentifier id='PVSystem{id}'/>
            <Location>roof</Location>
            <ModuleType>standard</ModuleType>
            <Tracking>fixed</Tracking>
            <ArrayAzimuth>{azimuth_deg}</ArrayAzimuth>
            <ArrayTilt>{tilt_deg}</ArrayTilt>
            <MaxPowerOutput>{capacity_w}</MaxPowerOutput>
            <SystemLossesFraction>0.14</SystemLossesFraction>
            <AttachedToInverter idref='Inverter1'/>
          </PVSystem>"#
        ));
    }
    block.push_str(
        r#"
          <Inverter>
            <SystemIdentifier id='Inverter1'/>
            <InverterEfficiency>0.96</InverterEfficiency>
          </Inverter>
        </Photovoltaics>"#,
    );
    let start = xml
        .find("<Photovoltaics>")
        .expect("base-pv.xml declares Photovoltaics");
    let end = xml
        .find("</Photovoltaics>")
        .expect("base-pv.xml closes Photovoltaics")
        + "</Photovoltaics>".len();
    format!("{}{}{}", &xml[..start], block, &xml[end..])
}

/// The sample with the given flat roofs and roof-mounted PV systems.
fn flat_roof_pv_xml(roofs: &[(&str, f64)], systems: &[(f64, f64, f64)]) -> String {
    photovoltaics_xml(&flat_roofs_xml(roofs), systems)
}

/// The dwelling's registered flat-roof surfaces, smallest area first. The
/// roof planes come from the parsed HPXML's roof boundaries, so the ceiling
/// floor (also tilt 0) and the PV orientation surfaces (1 m^2 placeholders)
/// never enter.
fn flat_roofs_by_area(
    dwelling: &Dwelling,
    xml: &str,
) -> Vec<hares_core::environment::SurfaceGeometry> {
    let building = hares_input::hpxml::parse_hpxml_str(xml).expect("the edited HPXML parses");
    let (roof_info, _) = hares_input::pv_sizing::extract_roof_info(&building);
    let roof_ids: Vec<u32> = roof_info
        .planes
        .iter()
        .filter(|plane| plane.tilt_deg.abs() < 1e-9)
        .filter_map(|plane| plane.boundary_index)
        .collect();
    let mut roofs: Vec<_> = dwelling
        .environment
        .surface_geometry()
        .iter()
        .filter(|surface| roof_ids.contains(&surface.surface_id))
        .cloned()
        .collect();
    roofs.sort_by(|a, b| a.area_m2.total_cmp(&b.area_m2));
    roofs
}

/// The roof boundary the named PV attaches to, or `None`.
fn pv_attachment(dwelling: &Dwelling, name: &str) -> Option<(u32, f64)> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .and_then(|eq| eq.pv_roof_attachments().first().copied())
}

/// A flat array on a building whose small flat garage roof (`Roof1`) is
/// declared before its larger flat main roof (`Roof2`) attaches to the
/// larger roof, whatever the roof declaration order. The old tie-break took
/// the first boundary on an equal orientation difference, so a 10 kW array
/// (about 47.6 m^2 of collector) landed on the ~40 m^2 garage and failed
/// coverage.
#[test]
fn flat_pv_attaches_to_the_largest_flat_roof_regardless_of_declaration_order() {
    let garage_first = [("Roof1", 430.56), ("Roof2", 1291.67)];
    let main_first = [("Roof2", 1291.67), ("Roof1", 430.56)];
    for (name, roofs) in [("garage-first", &garage_first), ("main-first", &main_first)] {
        let xml = flat_roof_pv_xml(roofs, &[(10_000.0, 0.0, 180.0)]);
        let dwelling = base_pv_dwelling(name, &xml).expect("the two-flat-roof dwelling builds");
        let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
        let smallest = roofs_by_area
            .first()
            .expect("the garage roof is registered");
        let largest = roofs_by_area.last().expect("the main roof is registered");
        assert!(
            dwelling
                .environment
                .pv_roof_coverage(largest.surface_id)
                .is_some(),
            "{name}: the array must shade the larger flat roof"
        );
        assert_eq!(
            dwelling.environment.pv_roof_coverage(smallest.surface_id),
            None,
            "{name}: the smaller garage roof must stay unshaded"
        );
    }
}

/// A flat array that would fit on the small garage roof alone still attaches
/// to the larger main roof: the selector takes the largest remaining area,
/// not the smallest roof that fits.
#[test]
fn flat_pv_that_would_fit_on_the_small_roof_still_attaches_to_the_largest() {
    let roofs = [("Roof1", 430.56), ("Roof2", 1291.67)];
    let xml = flat_roof_pv_xml(&roofs, &[(2_000.0, 0.0, 0.0)]);
    let dwelling = base_pv_dwelling("fits-small", &xml).expect("the dwelling builds");
    let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
    assert!(
        dwelling
            .environment
            .pv_roof_coverage(roofs_by_area.last().expect("main roof").surface_id)
            .is_some(),
        "a flat array that fits on the garage still takes the larger main roof"
    );
    assert_eq!(
        dwelling
            .environment
            .pv_roof_coverage(roofs_by_area.first().expect("garage roof").surface_id),
        None
    );
}

/// Three flat roofs tied on orientation pick the largest remaining area,
/// independently of their declaration order.
#[test]
fn orientation_tied_flat_roofs_pick_the_largest_remaining_area() {
    let ascending = [("Roof1", 430.56), ("Roof2", 861.11), ("Roof3", 1291.67)];
    let descending = [("Roof3", 1291.67), ("Roof2", 861.11), ("Roof1", 430.56)];
    for (name, roofs) in [("ascending", &ascending), ("descending", &descending)] {
        let xml = flat_roof_pv_xml(roofs, &[(2_000.0, 0.0, 180.0)]);
        let dwelling = base_pv_dwelling(name, &xml).expect("the three-flat-roof dwelling builds");
        let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
        assert_eq!(roofs_by_area.len(), 3);
        assert!(
            dwelling
                .environment
                .pv_roof_coverage(roofs_by_area[2].surface_id)
                .is_some(),
            "{name}: the largest remaining roof must carry the array"
        );
        assert!(
            roofs_by_area[..2].iter().all(|roof| dwelling
                .environment
                .pv_roof_coverage(roof.surface_id)
                .is_none()),
            "{name}: the smaller roofs stay unshaded"
        );
    }
}

/// Two flat roofs whose remaining areas differ by less than the area tie
/// tolerance break the tie by the smallest boundary index: the roof declared
/// first wins even though the second is microscopically larger.
#[test]
fn nearly_equal_area_flat_roofs_break_ties_by_smallest_boundary_index() {
    let roofs = [("Roof1", 861.11), ("Roof2", 861.110000000001)];
    let xml = flat_roof_pv_xml(&roofs, &[(2_000.0, 0.0, 180.0)]);
    let dwelling = base_pv_dwelling("nearly-equal-area", &xml).expect("the dwelling builds");
    let registered = flat_roofs_by_area(&dwelling, &xml);
    assert_eq!(registered.len(), 2);
    let area_delta = registered[1].area_m2 - registered[0].area_m2;
    assert!(
        area_delta > 0.0 && area_delta < 1e-9,
        "the fixture must be a positive sub-tolerance area difference, got {area_delta}"
    );
    let first = registered
        .into_iter()
        .min_by_key(|surface| surface.surface_id)
        .expect("a flat roof is registered");
    assert_eq!(
        pv_attachment(&dwelling, "PV")
            .expect("the array attaches")
            .0,
        first.surface_id,
        "nearly equal remaining areas must break by the smallest boundary index"
    );
}

/// Two flat roofs whose remaining areas differ by slightly more than the area
/// tie tolerance pick the larger roof even when it has a larger boundary index.
#[test]
fn area_difference_just_outside_epsilon_picks_the_larger_roof() {
    let roofs = [("Roof1", 861.11), ("Roof2", 861.1100001)];
    let xml = flat_roof_pv_xml(&roofs, &[(2_000.0, 0.0, 180.0)]);
    let dwelling = base_pv_dwelling("just-outside-area-eps", &xml).expect("the dwelling builds");
    let registered = flat_roofs_by_area(&dwelling, &xml);
    assert_eq!(registered.len(), 2);
    let smaller = &registered[0];
    let larger = &registered[1];
    let area_delta = larger.area_m2 - smaller.area_m2;
    assert!(
        area_delta > 1e-9 && area_delta < 1e-7,
        "the fixture must lie just outside ROOF_AREA_TIE_EPS_M2, got {area_delta}"
    );
    assert!(
        larger.surface_id > smaller.surface_id,
        "the larger roof must carry the higher boundary index so index tie-breaking cannot pass"
    );
    assert_eq!(
        pv_attachment(&dwelling, "PV")
            .expect("the array attaches")
            .0,
        larger.surface_id,
        "a remaining-area difference above the tie tolerance must pick the larger roof"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(smaller.surface_id),
        None,
        "the slightly smaller first roof must stay unshaded"
    );
}

/// Three oriented roofs whose summed orientation differences fall within the
/// tie tolerance pick the largest area, not the exact minimum or the first XML
/// boundary. Reversing the roof declarations does not change that outcome.
#[test]
fn nearly_tied_oriented_roofs_pick_the_largest_area_regardless_of_declaration_order() {
    let tilt_deg = (6.0_f64 / 12.0).atan().to_degrees();
    let small = ("Roof1", 645.83);
    let large = ("Roof2", 861.11);
    let medium = ("Roof3", 753.47);
    let exact = 180.0;
    let above = 180.00000000000005;
    let below = 179.99999999999994;
    let cases = [
        ("exact-first", [small, large, medium], [exact, above, below]),
        (
            "largest-first",
            [large, medium, small],
            [above, below, exact],
        ),
    ];
    for (name, roofs, azimuths) in cases {
        let mut xml = flat_roof_pv_xml(&roofs, &[(2_000.0, tilt_deg, 180.0)]);
        for azimuth in azimuths {
            xml = xml.replacen(
                "<Pitch>0.0</Pitch>",
                &format!("<Pitch>6.0</Pitch><Azimuth>{azimuth}</Azimuth>"),
                1,
            );
        }
        let dwelling = base_pv_dwelling(name, &xml).expect("the oriented dwelling builds");
        let mut registered: Vec<_> = pitched_roof(&dwelling).cloned().collect();
        registered.sort_by(|a, b| a.area_m2.total_cmp(&b.area_m2));
        assert_eq!(registered.len(), 3);
        assert!(
            dwelling
                .environment
                .pv_roof_coverage(registered[2].surface_id)
                .is_some(),
            "{name}: the largest roof in the orientation tie band must carry the array"
        );
        assert!(
            registered[..2].iter().all(|roof| dwelling
                .environment
                .pv_roof_coverage(roof.surface_id)
                .is_none()),
            "{name}: the exact-minimum and intermediate roofs stay unshaded"
        );
    }
}

/// Between two in-tolerance oriented roofs with genuinely different orientation
/// mismatches, the closer roof wins even when the farther roof is much larger,
/// regardless of XML declaration order.
#[test]
fn closer_oriented_smaller_roof_beats_larger_farther_roof_regardless_of_order() {
    let tilt_deg = (6.0_f64 / 12.0).atan().to_degrees();
    let small_closer = ("Roof1", 645.83, 182.0_f64);
    let large_farther = ("Roof2", 1291.67, 190.0_f64);
    let cases = [
        ("closer-first", [small_closer, large_farther]),
        ("larger-first", [large_farther, small_closer]),
    ];
    for (name, roofs) in cases {
        let flat_specs: Vec<(&str, f64)> = roofs.iter().map(|(id, area, _)| (*id, *area)).collect();
        let mut xml = flat_roof_pv_xml(&flat_specs, &[(2_000.0, tilt_deg, 180.0)]);
        for (_, _, azimuth) in roofs {
            xml = xml.replacen(
                "<Pitch>0.0</Pitch>",
                &format!("<Pitch>6.0</Pitch><Azimuth>{azimuth}</Azimuth>"),
                1,
            );
        }
        let dwelling = base_pv_dwelling(name, &xml).expect("the two-oriented-roof dwelling builds");
        let mut registered: Vec<_> = pitched_roof(&dwelling).cloned().collect();
        registered.sort_by(|a, b| a.area_m2.total_cmp(&b.area_m2));
        assert_eq!(registered.len(), 2);
        let closer = &registered[0];
        let farther = &registered[1];
        assert!(
            (closer.azimuth_deg - 182.0).abs() < 1e-9
                && (farther.azimuth_deg - 190.0).abs() < 1e-9
                && closer.area_m2 < farther.area_m2,
            "{name}: the smaller roof must be closer in orientation than the larger roof"
        );
        assert_eq!(
            pv_attachment(&dwelling, "PV"),
            Some((closer.surface_id, 2_000.0)),
            "{name}: closest orientation must win over larger roof area"
        );
        let expected = 2_000.0 * COLLECTOR_AREA_PER_W / closer.area_m2;
        assert_eq!(
            dwelling.environment.pv_roof_coverage(closer.surface_id),
            Some(expected),
            "{name}: the closer smaller roof must receive the array's shading"
        );
        assert_eq!(
            dwelling.environment.pv_roof_coverage(farther.surface_id),
            None,
            "{name}: the larger farther roof must receive zero coverage"
        );
    }
}

/// An orientation difference just outside `ORIENTATION_TIE_EPS_DEG` breaks out
/// of the tie band so the closer smaller roof beats the larger roof.
#[test]
fn orientation_difference_just_outside_epsilon_picks_the_closer_smaller_roof() {
    let tilt_deg = (6.0_f64 / 12.0).atan().to_degrees();
    let small_exact = ("Roof1", 645.83, 180.0_f64);
    let large_offset = ("Roof2", 1291.67, 180.00000000001_f64);
    let cases = [
        ("exact-first", [small_exact, large_offset]),
        ("larger-first", [large_offset, small_exact]),
    ];
    for (name, roofs) in cases {
        let flat_specs: Vec<(&str, f64)> = roofs.iter().map(|(id, area, _)| (*id, *area)).collect();
        let mut xml = flat_roof_pv_xml(&flat_specs, &[(2_000.0, tilt_deg, 180.0)]);
        for (_, _, azimuth) in roofs {
            xml = xml.replacen(
                "<Pitch>0.0</Pitch>",
                &format!("<Pitch>6.0</Pitch><Azimuth>{azimuth}</Azimuth>"),
                1,
            );
        }
        let dwelling = base_pv_dwelling(name, &xml).expect("the dwelling builds");
        let mut registered: Vec<_> = pitched_roof(&dwelling).cloned().collect();
        registered.sort_by(|a, b| a.area_m2.total_cmp(&b.area_m2));
        assert_eq!(registered.len(), 2);
        let closer = &registered[0];
        let farther = &registered[1];
        let az_delta = (farther.azimuth_deg - closer.azimuth_deg).abs();
        assert!(
            az_delta > 1e-12 && az_delta < 1e-9,
            "{name}: the fixture must lie just outside ORIENTATION_TIE_EPS_DEG, got {az_delta}"
        );
        assert_eq!(
            pv_attachment(&dwelling, "PV"),
            Some((closer.surface_id, 2_000.0)),
            "{name}: a mismatch above the orientation tie epsilon must pick the closer roof"
        );
        assert_eq!(
            dwelling.environment.pv_roof_coverage(farther.surface_id),
            None,
            "{name}: the larger roof outside the orientation tie band must stay unshaded"
        );
    }
}

/// Azimuth (15 deg) and tilt (10 deg) eligibility tolerances apply
/// independently: 12 deg passes azimuth but fails tilt, while 16 deg fails
/// azimuth at 0 deg tilt difference and 9 deg passes tilt at 0 deg azimuth
/// difference.
#[test]
fn azimuth_and_tilt_tolerances_apply_independently() {
    let roof_tilt = (6.0_f64 / 12.0).atan().to_degrees();
    let cases = [
        ("az-12-within-15", roof_tilt, 192.0_f64, true),
        ("az-16-above-15", roof_tilt, 196.0_f64, false),
        ("tilt-9-within-10", roof_tilt + 9.0, 180.0_f64, true),
        ("tilt-12-above-10", roof_tilt + 12.0, 180.0_f64, false),
    ];
    for (name, pv_tilt, pv_az, expect_attached) in cases {
        let xml = flat_roof_pv_xml(&[("Roof1", 861.11)], &[(2_000.0, pv_tilt, pv_az)]).replacen(
            "<Pitch>0.0</Pitch>",
            "<Pitch>6.0</Pitch><Azimuth>180</Azimuth>",
            1,
        );
        let mut dwelling = base_pv_dwelling(name, &xml).expect("the dwelling builds");
        let roof = pitched_roof(&dwelling)
            .find(|s| !s.omni_directional)
            .cloned()
            .expect("the oriented roof is registered");
        let warnings = build_warnings(&mut dwelling);
        if expect_attached {
            assert_eq!(
                pv_attachment(&dwelling, "PV"),
                Some((roof.surface_id, 2_000.0)),
                "{name}: in-tolerance array must attach"
            );
            assert!(
                dwelling
                    .environment
                    .pv_roof_coverage(roof.surface_id)
                    .is_some(),
                "{name}: in-tolerance array must shade the roof"
            );
            assert!(
                !warnings.iter().any(|m| m.contains("attaches to no roof")),
                "{name}: in-tolerance array must not warn: {warnings:?}"
            );
        } else {
            assert_eq!(
                pv_attachment(&dwelling, "PV"),
                None,
                "{name}: out-of-tolerance array must not attach"
            );
            assert_eq!(
                dwelling.environment.pv_roof_coverage(roof.surface_id),
                None,
                "{name}: out-of-tolerance array must leave roof unshaded"
            );
            assert!(
                warnings
                    .iter()
                    .any(|m| m.contains("attaches to no roof") && m.contains("away in azimuth")),
                "{name}: out-of-tolerance array must emit an oriented unattached warning: {warnings:?}"
            );
        }
    }
}

/// A 6 kW and a 10 kW array on 40 m^2 and 60 m^2 flat roofs both attach and
/// stay within coverage, whatever the `<PVSystem>` declaration order: the
/// 10 kW array takes the 60 m^2 roof first, leaving the 40 m^2 roof the
/// larger remaining area for the 6 kW array.
#[test]
fn multi_pv_allocation_is_independent_of_declaration_order() {
    let roofs = [("Roof1", 430.56), ("Roof2", 645.83)];
    let six_first = flat_roof_pv_xml(&roofs, &[(6_000.0, 0.0, 180.0), (10_000.0, 0.0, 180.0)]);
    let ten_first = flat_roof_pv_xml(&roofs, &[(10_000.0, 0.0, 180.0), (6_000.0, 0.0, 180.0)]);
    for (name, xml) in [("six-first", six_first), ("ten-first", ten_first)] {
        let dwelling = base_pv_dwelling(name, &xml).expect("the multi-PV dwelling builds");
        let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
        let small = &roofs_by_area[0];
        let large = &roofs_by_area[1];
        let small_coverage = dwelling
            .environment
            .pv_roof_coverage(small.surface_id)
            .expect("the 6 kW array shades the smaller roof");
        let large_coverage = dwelling
            .environment
            .pv_roof_coverage(large.surface_id)
            .expect("the 10 kW array shades the larger roof");
        assert!(small_coverage <= 1.0 && large_coverage <= 1.0);
        assert!(
            (large_coverage - 10_000.0 * COLLECTOR_AREA_PER_W / large.area_m2).abs() < 1e-12,
            "{name}: the 10 kW array must shade the larger roof"
        );
        assert!(
            (small_coverage - 6_000.0 * COLLECTOR_AREA_PER_W / small.area_m2).abs() < 1e-12,
            "{name}: the 6 kW array must shade the smaller roof"
        );
    }
}

#[test]
fn live_pv_add_reserves_resident_area_and_replacement_releases_the_evicted_array() {
    let roofs = [("Roof1", 430.56), ("Roof2", 645.83)];
    let xml = flat_roof_pv_xml(&roofs, &[(11_000.0, 0.0, 180.0)]);
    let mut dwelling = base_pv_dwelling("live-roof-reservation", &xml)
        .expect("the initial 11 kW array builds on the larger roof");
    let registered = flat_roofs_by_area(&dwelling, &xml);
    let small = &registered[0];
    let large = &registered[1];
    assert_eq!(
        pv_attachment(&dwelling, "PV"),
        Some((large.surface_id, 11_000.0))
    );

    dwelling
        .add_equipment_spec(common::sample_equipment_spec(
            "PV",
            "Second PV",
            json!({"capacity_w": 6_000.0, "tilt_deg": 0.0, "azimuth_deg": 180.0}),
        ))
        .expect("the second live array joins on the roof with more remaining area");
    assert_eq!(
        pv_attachment(&dwelling, "Second PV"),
        Some((small.surface_id, 6_000.0)),
        "the resident 11 kW array reserves the larger roof's area"
    );

    dwelling
        .replace_equipment_spec(
            "PV",
            common::sample_equipment_spec(
                "PV",
                "PV",
                json!({"capacity_w": 11_000.0, "tilt_deg": 0.0, "azimuth_deg": 180.0}),
            ),
        )
        .expect("the replacement fits on the larger roof once its evictee leaves");
    assert_eq!(
        pv_attachment(&dwelling, "PV"),
        Some((large.surface_id, 11_000.0)),
        "the evicted array must not reserve area against its own replacement"
    );
}

/// An explicit standalone attachment reserves its collector area before
/// automatic placement: a 10 kW array bound to the 60 m^2 roof leaves less
/// free area there than the 40 m^2 roof, so the automatic 6 kW array takes
/// the smaller roof instead of over-subscribing the larger.
#[test]
fn explicit_attachment_reserves_roof_area_before_auto_attachment() {
    let roofs = [("Roof1", 430.56), ("Roof2", 645.83)];
    let baseline_xml = flat_roof_pv_xml(&roofs, &[(6_000.0, 0.0, 180.0)]);
    let baseline =
        base_pv_dwelling("reserve-baseline", &baseline_xml).expect("the baseline builds");
    let large_id = flat_roofs_by_area(&baseline, &baseline_xml)
        .last()
        .expect("the larger roof is registered")
        .surface_id;

    let xml = flat_roof_pv_xml(&roofs, &[(6_000.0, 0.0, 180.0), (10_000.0, 0.0, 180.0)]);
    let dwelling = base_pv_dwelling_with_overrides(
        "reserve",
        &xml,
        json!({"PV #2": {"attached_boundary_id": large_id}}),
    )
    .expect("the explicitly attached dwelling builds");
    let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
    let small = &roofs_by_area[0];
    let large = &roofs_by_area[1];
    assert_eq!(
        pv_attachment(&dwelling, "PV #2"),
        Some((large.surface_id, 10_000.0)),
        "the explicit binding stays on the larger roof"
    );
    assert_eq!(
        pv_attachment(&dwelling, "PV #1"),
        Some((small.surface_id, 6_000.0)),
        "the automatic array takes the roof with the larger remaining area"
    );
}

/// A multi-array owner's per-array attachments reserve roof area before
/// automatic placement, exactly as a standalone explicit attachment does.
#[test]
fn multi_array_attachment_reserves_roof_area_before_auto_attachment() {
    let roofs = [("Roof1", 430.56), ("Roof2", 645.83)];
    let baseline_xml = flat_roof_pv_xml(&roofs, &[(6_000.0, 0.0, 180.0)]);
    let baseline =
        base_pv_dwelling("multi-reserve-baseline", &baseline_xml).expect("the baseline builds");
    let large_id = flat_roofs_by_area(&baseline, &baseline_xml)
        .last()
        .expect("the larger roof is registered")
        .surface_id;

    let xml = flat_roof_pv_xml(&roofs, &[(6_000.0, 0.0, 180.0), (10_000.0, 0.0, 180.0)]);
    let dwelling = base_pv_dwelling_with_overrides(
        "multi-reserve",
        &xml,
        json!({"PV #2": {
            "capacity_w": 10_000.0,
            "arrays": [{
                "capacity_w": 10_000.0,
                "tilt_deg": 0.0,
                "azimuth_deg": 180.0,
                "attached_boundary_id": large_id
            }]
        }}),
    )
    .expect("the multi-array dwelling builds");
    let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
    let small = &roofs_by_area[0];
    assert_eq!(
        pv_attachment(&dwelling, "PV #1"),
        Some((small.surface_id, 6_000.0)),
        "the automatic array takes the roof with the larger remaining area"
    );
}

/// A hybrid battery's explicit DC-PV attachment reserves roof area before a
/// standalone array's automatic placement, just like a standalone explicit
/// attachment does.
#[test]
fn hybrid_attachment_reserves_roof_area_before_auto_attachment() {
    let roofs = [("Roof1", 430.56), ("Roof2", 645.83)];
    let xml = photovoltaics_xml(
        &flat_roofs_in_xml(
            &std::fs::read_to_string(
                repo_root().join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
            )
            .expect("the PV-battery fixture reads"),
            &roofs,
        ),
        &[(6_000.0, 0.0, 180.0)],
    );
    let baseline = base_pv_dwelling_with_overrides(
        "hybrid-reserve-baseline",
        &xml,
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    )
    .expect("the baseline builds");
    let large_id = flat_roofs_by_area(&baseline, &xml)
        .last()
        .expect("the larger roof is registered")
        .surface_id;

    let dwelling = base_pv_dwelling_with_overrides(
        "hybrid-reserve",
        &xml,
        json!({"Battery": {
            "bms_mode": "\"Manual\"",
            "dc_pv": {
                "capacity_w": 10_000.0,
                "tilt_deg": 0.0,
                "azimuth_deg": 180.0,
                "attached_boundary_id": large_id
            },
            "inverter_ac_limit_w": 10_000.0
        }}),
    )
    .expect("the explicitly attached hybrid dwelling builds");
    let roofs_by_area = flat_roofs_by_area(&dwelling, &xml);
    let small = &roofs_by_area[0];
    let large = &roofs_by_area[1];
    assert_eq!(
        pv_attachment(&dwelling, "Battery"),
        Some((large.surface_id, 10_000.0)),
        "the hybrid's explicit binding stays on the larger roof"
    );
    assert_eq!(
        pv_attachment(&dwelling, "PV"),
        Some((small.surface_id, 6_000.0)),
        "the automatic standalone array takes the roof with the larger remaining area"
    );
}

/// A flat roof matches a tilted array, and a flat array at the inclusive tilt
/// threshold matches a tilted roof, independently of their azimuths.
#[test]
fn flat_roof_and_flat_pv_match_independently_of_azimuth() {
    let flat_roof_pitch = 12.0 * 1e-6_f64.to_radians().tan();
    let flat_roof = flat_roof_pv_xml(&[("Roof1", 861.11)], &[(4_000.0, 5.0, 0.0)]).replacen(
        "<Pitch>0.0</Pitch>",
        &format!("<Pitch>{flat_roof_pitch}</Pitch><Azimuth>90</Azimuth>"),
        1,
    );
    let five_degree_pitch = 12.0 * 5.0_f64.to_radians().tan();
    let flat_pv = photovoltaics_xml(&base_pv_xml(), &[(4_000.0, 1e-6, 0.0)]).replacen(
        "<Pitch>6.0</Pitch>",
        &format!("<Pitch>{five_degree_pitch}</Pitch><Azimuth>90</Azimuth>"),
        1,
    );
    for (name, xml) in [("flat-roof", flat_roof), ("flat-pv", flat_pv)] {
        let mut dwelling = base_pv_dwelling(name, &xml).expect("the dwelling builds");
        assert!(
            pv_attachment(&dwelling, "PV").is_some(),
            "{name}: the flat plane must match despite the 90 degree azimuth difference"
        );
        assert!(
            !dwelling
                .take_warnings()
                .iter()
                .any(|warning| warning.message.contains("attaches to no roof")),
            "{name}: a matching flat plane must not warn"
        );
    }
}

/// A flat roof has no azimuth to compare, so the unattached warning reports
/// the tilt difference alone rather than inventing an azimuth difference.
#[test]
fn unattached_warning_reports_no_azimuth_for_a_flat_roof() {
    let xml = flat_roof_pv_xml(&[("Roof1", 861.11)], &[(4_000.0, 80.0, 0.0)]).replacen(
        "<Pitch>0.0</Pitch>",
        "<Pitch>0.0</Pitch><Azimuth>90</Azimuth>",
        1,
    );
    let mut dwelling = base_pv_dwelling("flat-warning", &xml).expect("the dwelling builds");
    let warnings = build_warnings(&mut dwelling);
    let message = warnings
        .iter()
        .find(|message| message.contains("attaches to no roof"))
        .expect("the 80 degree array attaches to no roof");
    assert!(
        message.contains("has no azimuth to compare"),
        "the warning must report no azimuth to compare: {message}"
    );
    assert!(
        !message.contains("away in azimuth"),
        "the warning must not invent an azimuth difference: {message}"
    );
}

/// A flat PV array has no azimuth to compare either, so its unattached
/// warning reports the tilt difference alone rather than inventing an
/// azimuth difference.
#[test]
fn unattached_warning_reports_no_azimuth_for_a_flat_pv() {
    let xml = base_pv_xml().replacen(
        "<Pitch>6.0</Pitch>",
        "<Pitch>6.0</Pitch><Azimuth>180</Azimuth>",
        1,
    );
    let mut dwelling =
        base_pv_dwelling_with_overrides("flat-pv-warning", &xml, json!({"PV": {"tilt_deg": 0.0}}))
            .expect("the dwelling builds");
    let warnings = dwelling.take_warnings();
    let messages: Vec<&String> = warnings
        .iter()
        .map(|warning| &warning.message)
        .filter(|message| message.contains("attaches to no roof"))
        .collect();
    assert_eq!(
        messages.len(),
        2,
        "both flat arrays attach to no roof: {warnings:?}"
    );
    for message in messages {
        assert!(
            message.contains("array is flat"),
            "a flat array's warning must identify the flat array rather than claiming the sloped \
             roof lacks an azimuth: {message}"
        );
        assert!(
            !message.contains("away in azimuth") && !message.contains("'Roof1' has no azimuth"),
            "a flat array's warning must neither report an azimuth difference nor claim the \
             sloped roof has no azimuth: {message}"
        );
    }
}

/// Unattached warnings follow declaration order even though the
/// descending-capacity allocation visits the larger array first.
#[test]
fn unattached_warnings_emit_in_declaration_order() {
    let xml = base_pv_xml().replacen(
        "<Pitch>6.0</Pitch>",
        "<Pitch>6.0</Pitch><Azimuth>180</Azimuth>",
        1,
    );
    let mut dwelling = base_pv_dwelling_with_overrides(
        "warn-order",
        &xml,
        json!({
            "PV #1": {"capacity_w": 1_000.0, "azimuth_deg": 90.0},
            "PV #2": {"capacity_w": 9_000.0, "azimuth_deg": 90.0},
        }),
    )
    .expect("the dwelling builds");
    let warnings = dwelling.take_warnings();
    let order: Vec<&str> = warnings
        .iter()
        .map(|warning| warning.message.as_str())
        .filter(|message| message.contains("attaches to no roof"))
        .map(|message| {
            if message.contains("PV #1") {
                "PV #1"
            } else {
                "PV #2"
            }
        })
        .collect();
    assert_eq!(
        order,
        vec!["PV #1", "PV #2"],
        "unattached warnings must follow declaration order: {warnings:?}"
    );
}

/// `<Location>ground</Location>` and `<Location>other</Location>` assemble
/// detached with no shading and no attachment warning, even when the array's
/// collector area exceeds the roof's.
#[test]
fn ground_and_other_mounts_assemble_detached_without_warning() {
    for location in ["ground", "other"] {
        let xml = base_pv_xml()
            .replace(
                "<Location>roof</Location>",
                &format!("<Location>{location}</Location>"),
            )
            .replace(
                "<MaxPowerOutput>4000.0</MaxPowerOutput>",
                "<MaxPowerOutput>40000.0</MaxPowerOutput>",
            );
        let mut dwelling = base_pv_dwelling(location, &xml).expect("a non-roof mount builds");
        assert!(
            dwelling
                .equipment()
                .iter()
                .all(|eq| eq.pv_roof_attachments().is_empty()),
            "{location}: a non-roof array attaches to no roof"
        );
        let roof = omni_roof(&dwelling);
        assert_eq!(
            dwelling.environment.pv_roof_coverage(roof.surface_id),
            None,
            "{location}: a non-roof array shades no roof"
        );
        assert!(
            !build_warnings(&mut dwelling)
                .iter()
                .any(|message| message.contains("attaches to no roof")),
            "{location}: a non-roof array must not warn"
        );
    }
}

/// `<Location>wall</Location>` is not in the HPXML enumeration, so the build
/// fails closed naming the field.
#[test]
fn wall_mount_location_fails_the_build() {
    let xml = base_pv_xml().replacen("<Location>roof</Location>", "<Location>wall</Location>", 1);
    let err = base_pv_dwelling("wall-mount", &xml)
        .map(|_| ())
        .expect_err("a wall mount fails the build");
    let message = err.to_string();
    assert!(
        message.contains("PVSystem/Location"),
        "the error must name the HPXML field, got: {message}"
    );
}
