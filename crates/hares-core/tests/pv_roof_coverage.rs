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

fn base_pv_dwelling_with_config(
    name: &str,
    xml: &str,
    sim_config: hares_input::SimulationConfig,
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
        settings: DwellingSettings::new(sim_config, Some(json!({})), 1, None),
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
