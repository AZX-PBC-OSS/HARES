//! Multi-zone blueprint behavior: geometry.

use super::*;
use crate::multizone_fixture::*;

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
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#
    ))));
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
    let exterior: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().name == "Exterior Lighting")
        .collect();
    assert_eq!(exterior.len(), 1, "exterior lighting is never split");
    assert_eq!(
        exterior[0].descriptor().zone,
        None,
        "exterior lighting stays zoneless instead of becoming an indoor gain"
    );
    let step = dwelling.step().expect("the apportioned dwelling steps");
    assert_eq!(step.zone_temperatures_c.len(), 3);
}

#[test]
fn two_conditioned_zoneless_exterior_loads_skip_hvac_capacitance() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(4 * 3600, 900, None);
    let mut xml = cz2a_xml_text();
    let water_heater_start = xml
        .find("<WaterHeatingSystem>")
        .expect("the fixture's water heater opens");
    let water_heater_end = xml
        .find("</WaterHeatingSystem>")
        .expect("the fixture's water heater closes")
        + "</WaterHeatingSystem>".len();
    xml.replace_range(water_heater_start..water_heater_end, "");
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        two_conditioned_manifest(
            r#"
[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4
"#,
        )
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        ),
    )));

    let mut dwelling = Dwelling::from_config(config)
        .expect("two conditioned zones do not make exterior lighting request HVAC capacitance");
    assert!(
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Exterior Lighting")
            .is_some_and(|eq| eq.descriptor().zone.is_none()),
        "the assembled exterior light remains zoneless"
    );

    let mut spec = common::sample_equipment_spec(
        "Exterior Lighting",
        "Live Exterior Lighting",
        serde_json::json!({"annual_electric_j": 1_000_000.0}),
    );
    spec.parameters.remove("zone_id");
    dwelling
        .add_equipment_spec(spec)
        .expect("the live zoneless exterior load also skips HVAC capacitance");
    let added = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Exterior Lighting")
        .expect("the live exterior load joins the roster");
    assert_eq!(added.descriptor().zone, None);
    dwelling.step().expect("the enlarged roster steps");
}

#[test]
fn single_indoor_zone_with_non_indoor_doorway_takes_the_multi_zone_paths() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let toml = |occupancy: &str| {
        let manifest = living_with_storage_attic_doorway_manifest(1.0, occupancy);
        synthetic_two_zone_toml(&manifest, "", "")
            .replace("occupants_present = false", "occupants_present = true")
    };
    let unbound_path = dir.path().join("unbound.toml");
    std::fs::write(&unbound_path, toml("")).expect("write unbound toml");
    let err = Dwelling::from_toml_config(&unbound_path)
        .err()
        .expect("the doorway makes the building multi-zone, so unassigned occupancy fails closed");
    assert!(
        err.to_string()
            .contains("explicit per-zone occupancy assignments"),
        "the error names the missing occupancy assignments: {err}"
    );

    let bound_path = dir.path().join("bound.toml");
    std::fs::write(
        &bound_path,
        toml("\n[[occupancy]]\nzone_key = \"living\"\nshare = 1.0"),
    )
    .expect("write bound toml");
    let mut dwelling = Dwelling::from_toml_config(&bound_path)
        .expect("the assigned single-indoor-zone doorway dwelling builds");
    assert!(
        dwelling
            .blueprint()
            .inputs()
            .hpxml
            .building()
            .is_multi_zone()
    );
    assert!(dwelling.thermal_solver().is_multi_zone());
    let model = dwelling.resolved_model();
    assert_eq!(model.zones.len(), 2);
    let doorway = model
        .doorways
        .iter()
        .find(|doorway| doorway.connection_id == "living-attic-hatch")
        .expect("the resolved model reports the doorway");
    assert_eq!(doorway.sizing_open_fraction, 1.0);
    for _ in 0..2 {
        dwelling.step().expect("the doorway-coupled step runs");
    }
}

#[test]
fn single_indoor_zone_with_non_indoor_doorway_uses_doorway_sizing_open_fraction() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let sized_capacity = |sizing_open_fraction: f64| {
        let manifest = living_with_storage_attic_doorway_manifest(sizing_open_fraction, "");
        let toml = synthetic_two_zone_toml(&manifest, "", "")
            .replace("heating_capacity_kbtu_h = 30.0\n", "");
        let path = dir
            .path()
            .join(format!("sized-{sizing_open_fraction}.toml"));
        std::fs::write(&path, toml).expect("write autosizing toml");
        let dwelling =
            Dwelling::from_toml_config(&path).expect("the autosized doorway dwelling builds");
        dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().equipment_type.as_ref() == "Ideal HVAC")
            .expect("the ideal HVAC is present")
            .resolved_parameters()
            .iter()
            .find(|parameter| parameter.name == "rated_capacity_w")
            .expect("the ideal HVAC publishes rated_capacity_w")
            .value
    };
    let closed = sized_capacity(0.0);
    let open = sized_capacity(1.0);
    assert!(
        closed.is_finite() && open.is_finite(),
        "the doorway-sized capacities must be finite: closed={closed}, open={open}"
    );
    assert!(
        (open - closed).abs() > 1e-6,
        "the resolved doorway sizing open fraction must drive the design-day load: \
         closed={closed} W, open={open} W"
    );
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

#[test]
fn multi_zone_unbound_hvac_and_zero_exterior_basis_leakage_fail_closed() {
    use hares_core::{Dwelling, DwellingBlueprint};
    // Two conditioned zones with no manifest hvac_bindings fail closed.
    let mut unbound_hvac = cz2a_config(3600, 900, None);
    unbound_hvac.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        r#"
schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
[[zones]]
key = "bedroom"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
"#
    ))));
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
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}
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
"#
    ))));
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
fn manifest_geometry_overrides_reconcile_building_conditioned_totals() {
    use hares_core::Dwelling;

    // A one-zone explicit volume override reconciles the building totals and
    // reaches the infiltration height estimate that reads the ceiling height.
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text();
    let without_declared_height = xml.replace("<InfiltrationHeight>8.0</InfiltrationHeight>", "");
    assert_ne!(without_declared_height, xml);
    config.hpxml = InputSource::Text(std::sync::Arc::from(without_declared_height));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 333.0
"#,
    )));
    let dwelling = Dwelling::from_config(config).expect("the 333 m3 override dwelling builds");
    let building = dwelling.blueprint().inputs().hpxml.building();
    let expected_height = 333.0_f64 / 111.483648;
    assert!((building.conditioned_volume_m3 - 333.0).abs() < 1e-6);
    assert!((building.ceiling_height_m - expected_height).abs() < 1e-9);
    let living = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("zone 1 exists");
    assert!((living.volume_m3 - 333.0).abs() < 1e-6);
    assert_eq!(living.floor_area_m2, Some(111.483648));
    let infiltration_height = dwelling
        .resolved_model()
        .infiltration
        .height_m
        .expect("the AIM-2 path records its infiltration height");
    assert!(
        (infiltration_height - expected_height).abs() < 1e-6,
        "the infiltration height estimate reads the reconciled ceiling height: {infiltration_height}"
    );

    // Reclassifying the sunroom as unconditioned shrinks the derived
    // conditioned totals to the living zone alone.
    let split = Dwelling::from_config(multi_zone_manifest_config())
        .expect("the living-sunroom split dwelling builds");
    let split_building = split.blueprint().inputs().hpxml.building();
    assert!((split_building.conditioned_volume_m3 - 181.227817).abs() < 1e-6);
    assert!(
        (split_building.ceiling_height_m - (181.227817 / 74.322432)).abs() < 1e-6,
        "the derived ceiling height is the conditioned volume over the conditioned area"
    );
    assert!((split_building.ceiling_height_m - 2.4384).abs() < 1e-6);
    let split_sunroom = split_building
        .zones
        .iter()
        .find(|zone| zone.key == hares_types::ZoneKey::from("sunroom"))
        .expect("the split carries a sunroom zone");
    assert_eq!(
        split_sunroom.conditioning,
        hares_types::Conditioning::Unconditioned
    );
    let total_indoor_volume: f64 = split_building
        .zones
        .iter()
        .filter(|zone| zone.kind == hares_types::SpaceKind::Indoor)
        .filter_map(|zone| zone.volume_m3)
        .sum();
    assert!((total_indoor_volume - 271.841727).abs() < 1e-6);

    // The canonical three-zone fixture derives the conditioned living and
    // bedroom totals while the unconditioned sunroom stays out.
    let three_zone = multizone_dwelling(1, false, Vec::new());
    let three_building = three_zone.blueprint().inputs().hpxml.building();
    assert!((three_building.conditioned_volume_m3 - 227.557418).abs() < 1e-6);
    assert!((three_building.ceiling_height_m - 2.4384).abs() < 1e-6);
    let three_indoor_volume: f64 = three_building
        .zones
        .iter()
        .filter(|zone| zone.kind == hares_types::SpaceKind::Indoor)
        .filter_map(|zone| zone.volume_m3)
        .sum();
    assert!((three_indoor_volume - 271.841727).abs() < 1e-6);
}

#[test]
fn manifest_geometry_fails_closed_without_a_conditioned_indoor_zone() {
    use hares_core::Dwelling;

    let mut unconditioned_only = cz2a_config(3600, 900, None);
    unconditioned_only.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.841727
"#,
    )));
    let err = Dwelling::from_config(unconditioned_only)
        .err()
        .expect("an unconditioned-only manifest must fail closed");
    assert!(
        err.to_string()
            .contains("must declare at least one conditioned indoor zone"),
        "the error names the missing conditioned indoor zone: {err}"
    );

    let mut no_indoor = cz2a_config(3600, 900, None);
    no_indoor.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#,
    )));
    let err = Dwelling::from_config(no_indoor)
        .err()
        .expect("a non-empty manifest without an indoor zone must fail closed");
    assert!(
        err.to_string()
            .contains("must declare at least one indoor zone"),
        "the error names the missing indoor zone: {err}"
    );
}

#[test]
fn manifest_geometry_rejects_setpoints_on_unconditioned_indoor_zones_at_assembly() {
    use hares_core::Dwelling;

    let mut config = cz2a_config(3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 181.227817
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 37.161216
volume_m3 = 90.613909
heating_setpoint_c = 20.0
"#,
    )));
    let err = Dwelling::from_config(config)
        .err()
        .expect("setpoints on an unconditioned indoor zone must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("sunroom")
            && message.contains("heating_setpoint_c")
            && message.contains("an unconditioned indoor zone"),
        "the error names the zone, field, and unconditioned rule: {message}"
    );
}
