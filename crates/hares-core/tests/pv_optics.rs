//! Assembled-dwelling coverage for the active PV optics, part-load inverter,
//! device export cap and bifacial rear irradiance.
//!
//! These tests run the real assembly path (`Dwelling::from_config`) and the
//! typed override channel, so the conditional telemetry, the automatic rear
//! Perez surface registration and the catalogue's mixed-declaration merge are
//! verified end to end rather than at the equipment unit boundary.

use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::{Equipment, EquipmentConfig, EquipmentRegistry, PvConfig};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_types::{SurfaceIrradiance, telemetry_keys as tk};
use serde_json::json;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config() -> SimulationConfig {
    SimulationConfig::from_toml(
        r#"
start_time = "2023-06-01T12:00:00-07:00"
duration = 21600
time_res = 900
"#,
    )
    .expect("the sim config parses")
}

/// The base-pv sample dwelling with the given typed overrides.
fn base_pv_dwelling(overrides: serde_json::Value) -> Dwelling {
    let root = repo_root();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples/base-pv.xml")),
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
    .expect("the base-pv dwelling builds")
}

/// Build a dwelling from the given HPXML text with the sample schedule,
/// weather, defaults and typed overrides.
fn dwelling_from_hpxml(xml: &str, overrides: serde_json::Value) -> Dwelling {
    let root = repo_root();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Text(xml.into()),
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
    .expect("the HPXML dwelling builds")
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
    messages.extend(dwelling.take_warnings().into_iter().map(|w| w.message));
    messages
}

/// The base-pv sample rewritten to one 9 kW horizontal south-facing array.
fn nine_kw_horizontal_hpxml() -> String {
    let root = repo_root();
    let base = std::fs::read_to_string(root.join("tests/fixtures/hpxml/ochre_samples/base-pv.xml"))
        .expect("base-pv.xml reads");
    let start = base
        .find("<Photovoltaics>")
        .expect("base-pv.xml carries PV");
    let end = base
        .find("</Photovoltaics>")
        .expect("base-pv.xml closes PV")
        + "</Photovoltaics>".len();
    let photovoltaics = r#"<Photovoltaics>
          <PVSystem>
            <SystemIdentifier id='PVSystem1'/>
            <Location>roof</Location>
            <ModuleType>standard</ModuleType>
            <Tracking>fixed</Tracking>
            <ArrayAzimuth>180</ArrayAzimuth>
            <ArrayTilt>0.0</ArrayTilt>
            <MaxPowerOutput>9000.0</MaxPowerOutput>
            <SystemLossesFraction>0.14</SystemLossesFraction>
            <AttachedToInverter idref='Inverter1'/>
          </PVSystem>
          <Inverter>
            <SystemIdentifier id='Inverter1'/>
            <InverterEfficiency>0.96</InverterEfficiency>
          </Inverter>
        </Photovoltaics>"#;
    format!("{}{}{}", &base[..start], photovoltaics, &base[end..])
}

/// The PV equipment named `name`.
fn pv<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries {name}"))
        .as_ref()
}

/// Whether the environment has registered a surface with this id.
fn registered(dwelling: &Dwelling, surface_id: u32) -> bool {
    dwelling
        .environment
        .surface_geometry()
        .iter()
        .any(|surface| surface.surface_id == surface_id)
}

/// A monofacial single-array PV at the base-pv sample's second array
/// orientation.
fn monofacial_pv_config() -> PvConfig {
    PvConfig {
        equipment_id: None,
        zone_id: None,
        capacity_w: 1500.0,
        tilt_deg: Some(20.0),
        azimuth_deg: Some(90.0),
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
        export_limit_w: None,
        surface_resolution_deg: None,
        sam_lut_path: None,
        soiling: None,
        shading: None,
        iam: None,
        inverter_model: None,
        bifacial: None,
        arrays: None,
        der_1547: None,
    }
}

/// The typed override enabling an incidence-angle modifier, a part-load
/// inverter, an export cap and opposite-surface bifacial rear irradiance on
/// every PV array.
fn active_optics_override() -> serde_json::Value {
    json!({
        "PV": {
            "iam": {"model": "martin_ruiz"},
            "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8},
            "inverter_efficiency": null,
            "inverter_model": {
                "model": "sandia",
                "p_dc0_w": 4200.0,
                "p_s0_w": 50.0,
                "c0_per_w": -2e-6
            },
            "inverter_capacity_w": 4000.0,
            "export_limit_w": 1000.0
        }
    })
}

#[test]
fn an_assembled_dwelling_runs_with_active_optics_inverter_and_export_cap() {
    let mut dwelling = base_pv_dwelling(active_optics_override());
    // Midday: the PV generates through the part-load inverter and the export
    // cap, and the conditional internal channels are present.
    for _ in 0..4 {
        dwelling.step().expect("the active-optics dwelling steps");
    }
    let pv = pv(&dwelling, "PV #1");
    let ac = pv
        .telemetry()
        .get(tk::AC_POWER_KW)
        .expect("AC power is published");
    assert!(
        (ac - 1000.0).abs() < 1e-6,
        "the device export cap binds through real assembly: {ac}"
    );
    let iam = pv
        .telemetry()
        .get(tk::IAM_FACTOR)
        .expect("an active modifier registers IAM_FACTOR");
    assert!(
        iam > 0.0 && iam < 1.0,
        "the assembled array applies its optical modifier: {iam}"
    );
    let rear = pv
        .telemetry()
        .get(tk::REAR_IRRADIANCE_W_M2)
        .expect("an active bifacial model registers REAR_IRRADIANCE_W_M2");
    assert!(
        rear > 0.0,
        "the assembled array harvests its registered rear surface: {rear}"
    );
}

#[test]
fn opposite_surface_registers_and_reclaims_the_rear_perez_surface() {
    let mut dwelling = base_pv_dwelling(json!({
        "PV": {"bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}}
    }));

    let orientations = pv(&dwelling, "PV #1").pv_orientations();
    assert_eq!(
        orientations.len(),
        2,
        "a bifacial single-array PV publishes its front and opposite rear orientation"
    );
    for orientation in &orientations {
        assert!(
            registered(&dwelling, orientation.surface_id),
            "assembly registers the PV surface {}",
            orientation.surface_id
        );
    }

    let removed = dwelling
        .remove_equipment("PV #1")
        .expect("the first assembled panel removes");
    for orientation in removed.pv_orientations() {
        assert!(
            !registered(&dwelling, orientation.surface_id),
            "the removal reclaims the panel's surface {}",
            orientation.surface_id
        );
    }

    dwelling
        .add_equipment(removed)
        .expect("the bifacial panel rejoins the roster");
    for orientation in pv(&dwelling, "PV #1").pv_orientations() {
        assert!(
            registered(&dwelling, orientation.surface_id),
            "re-adding the panel restores its surface {}",
            orientation.surface_id
        );
    }
}

#[test]
fn replacing_bifacial_with_monofacial_reclaims_the_rear_perez_surface() {
    let mut dwelling = base_pv_dwelling(json!({
        "PV": {"bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}}
    }));
    let old_rear = pv(&dwelling, "PV #1").pv_orientations()[1].surface_id;
    assert!(registered(&dwelling, old_rear));

    // The replacement's front orientation is already registered for PV #2,
    // so initialization uses the live environment without manual surfaces.
    let config = EquipmentConfig::from_typed(
        "PV #1".to_string(),
        "PV".to_string(),
        monofacial_pv_config(),
    )
    .expect("the monofacial replacement config converts");
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the monofacial replacement");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initializes against the live environment");
    dwelling
        .replace_equipment("PV #1", replacement)
        .expect("the monofacial replacement joins the roster");

    assert!(
        !registered(&dwelling, old_rear),
        "the replaced panel's rear surface leaves with it"
    );
    assert_eq!(pv(&dwelling, "PV #1").pv_orientations().len(), 1);
}

#[test]
fn a_single_array_bifacial_pv_still_auto_attaches_to_its_roof() {
    let dwelling = base_pv_dwelling(json!({
        "PV": {"bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}}
    }));
    for name in ["PV #1", "PV #2"] {
        let attachments = pv(&dwelling, name).pv_roof_attachments();
        assert!(
            !attachments.is_empty(),
            "{name} must still auto-attach to its matching roof boundary"
        );
    }
}

#[test]
fn a_bifacial_and_a_monofacial_pv_build_one_catalogue_without_conflict() {
    let mut dwelling = base_pv_dwelling(json!({
        "PV": {
            "iam": {"model": "martin_ruiz"},
            "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}
        }
    }));
    // Make the roster mixed: the surviving assembled panel is bifacial, the
    // added replacement is monofacial.
    dwelling
        .remove_equipment("PV #2")
        .expect("the second assembled panel removes");
    let config = EquipmentConfig::from_typed(
        "PV Mono".to_string(),
        "PV".to_string(),
        monofacial_pv_config(),
    )
    .expect("the monofacial config converts");
    let surface_id = config
        .require_typed::<PvConfig>("PV")
        .expect("the typed config is readable")
        .array_orientations("PV Mono")
        .expect("the monofacial orientation resolves")[0]
        .surface_id;
    // The roster change registers the orientation surface; seed the
    // initialization environment with a placeholder, as the replace path does.
    let mut init_env = dwelling.latest_env().clone();
    init_env.weather.solar_irradiance.push(SurfaceIrradiance {
        surface_id,
        direct_w_m2: 0.0,
        diffuse_w_m2: 0.0,
        reflected_w_m2: 0.0,
        angle_of_incidence_rad: 0.0,
    });
    let mut mono = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the monofacial PV");
    mono.init(&config, &init_env)
        .expect("the monofacial PV initializes against the live environment");
    dwelling
        .add_equipment(mono)
        .expect("the mixed monofacial and bifacial roster builds one catalogue");

    let catalogue = dwelling.catalogue();
    for variable in catalogue.variables() {
        if let Some(key) = catalogue.telemetry_key(&variable.name) {
            assert_ne!(
                key,
                tk::IAM_FACTOR,
                "the internal IAM channel must not become a catalogue column"
            );
            assert_ne!(
                key,
                tk::REAR_IRRADIANCE_W_M2,
                "the internal rear-irradiance channel must not become a catalogue column"
            );
        }
    }
}

/// The base-pv-battery sample dwelling with the given typed overrides: the
/// sample carries two standalone PV systems and one AC-coupled battery, so
/// a `dc_pv` override on the battery makes a mixed roster.
fn base_pv_battery_dwelling(overrides: serde_json::Value) -> Dwelling {
    let root = repo_root();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        ),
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
    .expect("the base-pv-battery dwelling builds")
}

/// A hybrid battery whose DC array carries the same active optics as the
/// standalone PV override below, so both declare `IAM_FACTOR` and
/// `REAR_IRRADIANCE_W_M2`.
fn hybrid_optics_override() -> serde_json::Value {
    json!({
        "PV": {
            "iam": {"model": "martin_ruiz"},
            "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}
        },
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
                "tilt_deg": 20.0,
                "azimuth_deg": 90.0,
                "iam": {"model": "martin_ruiz"},
                "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8}
            },
            "inverter_ac_limit_w": 5000.0
        }
    })
}

/// A hybrid battery with active IAM and bifacial optics coexists with the
/// sample's two standalone PV systems in one catalogue: the shared keys
/// declare identically, so assembly succeeds with zero
/// `CatalogueError::DeclarationConflict`, and both the PV and hybrid
/// publish the conditional optical channels.
#[test]
fn hybrid_and_standalone_pv_build_one_catalogue_without_conflict() {
    let mut dwelling = base_pv_battery_dwelling(hybrid_optics_override());
    // Assembly already built the catalogue over the mixed roster; a
    // declaration conflict would have failed `from_config`.
    let catalogue = dwelling.catalogue();
    assert!(
        catalogue
            .variables()
            .iter()
            .any(|v| v.name.as_ref() == "PV End Use Electric Power (kW)"),
        "the mixed roster still emits the shared PV end-use column"
    );

    for _ in 0..4 {
        dwelling.step().expect("the mixed-optics dwelling steps");
    }
    let battery = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("the dwelling carries its battery")
        .as_ref();
    assert!(
        battery.telemetry().get(tk::IAM_FACTOR).is_some(),
        "the hybrid publishes its IAM channel beside the standalone PV"
    );
    assert!(
        battery.telemetry().get(tk::REAR_IRRADIANCE_W_M2).is_some(),
        "the hybrid publishes its rear-irradiance channel beside the standalone PV"
    );
    // The hybrid never overwrites the battery's own cell temperature with
    // the PV module temperature.
    assert!(
        battery.telemetry().get(tk::CELL_TEMP_C).is_some(),
        "the hybrid keeps its own CELL_TEMP_C channel"
    );
}

/// The HPXML PV defaults attenuate a 9 kW horizontal south-facing array end
/// to end through the real assembly: the resolved `Physical` IAM publishes a
/// sub-unity `iam_factor` and delivers less AC than the same dwelling with an
/// explicit `iam: {"model": "none"}` override.
#[test]
fn hpxml_pv_defaults_attenuate_a_nine_kw_horizontal_array_end_to_end() {
    let xml = nine_kw_horizontal_hpxml();
    let mut attenuated = dwelling_from_hpxml(&xml, json!({}));
    let mut unattenuated = dwelling_from_hpxml(&xml, json!({"PV": {"iam": {"model": "none"}}}));
    for step in 0..4 {
        attenuated
            .step()
            .unwrap_or_else(|err| panic!("default HPXML PV step {step}: {err:?}"));
        unattenuated
            .step()
            .unwrap_or_else(|err| panic!("no-IAM override step {step}: {err:?}"));
    }

    let attenuated_pv = pv(&attenuated, "PV");
    let unattenuated_pv = pv(&unattenuated, "PV");
    let iam_factor = attenuated_pv
        .telemetry()
        .get(tk::IAM_FACTOR)
        .expect("the HPXML default physical IAM publishes IAM_FACTOR");
    assert!(
        iam_factor > 0.0 && iam_factor < 1.0,
        "HPXML default physical IAM must attenuate the array: {iam_factor}"
    );
    assert_eq!(
        unattenuated_pv.telemetry().get(tk::IAM_FACTOR),
        None,
        "an explicit iam none override disables the default modifier"
    );

    let attenuated_ac = attenuated_pv
        .telemetry()
        .get(tk::AC_POWER_KW)
        .expect("PV AC telemetry");
    let unattenuated_ac = unattenuated_pv
        .telemetry()
        .get(tk::AC_POWER_KW)
        .expect("PV AC telemetry");
    assert!(unattenuated_ac > 0.0, "midday PV must generate");
    assert!(
        attenuated_ac < unattenuated_ac,
        "the HPXML default physical IAM must deliver less AC: {attenuated_ac} kW vs {unattenuated_ac} kW"
    );
}

/// An HPXML inverter efficiency in `(0.995, 1.0]` falls back to the flat
/// scalar efficiency with a structured warning that reaches the assembled
/// dwelling, and the stepped PV reports that scalar efficiency.
#[test]
fn hpxml_idealized_inverter_efficiency_falls_back_with_a_dwelling_warning() {
    let root = repo_root();
    let base = std::fs::read_to_string(root.join("tests/fixtures/hpxml/ochre_samples/base-pv.xml"))
        .expect("base-pv.xml reads");
    let xml = base.replace(
        "<InverterEfficiency>0.96</InverterEfficiency>",
        "<InverterEfficiency>0.997</InverterEfficiency>",
    );
    assert_ne!(xml, base, "base-pv.xml declares an inverter efficiency");
    let mut dwelling = dwelling_from_hpxml(&xml, json!({}));
    let warnings = build_warnings(&mut dwelling);
    assert!(
        warnings.iter().any(|message| {
            message.contains("PVSystem1")
                && message.contains("InverterEfficiency")
                && message.contains("0.997")
                && message.contains("0.995")
        }),
        "the idealized inverter efficiency must warn through the dwelling: {warnings:?}"
    );

    dwelling.step().expect("the fallback dwelling steps");
    let pv = pv(&dwelling, "PV #1");
    assert_eq!(
        pv.telemetry().get(tk::INVERTER_EFFICIENCY),
        Some(0.997),
        "the scalar fallback reports the flat inverter efficiency"
    );
}
