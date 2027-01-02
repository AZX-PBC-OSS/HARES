//! Manifest `[[mini_split_systems]]` parsing, validation, and materialization.

use std::path::PathBuf;

use hares_equipment::{ConfigPayload, MultiHeadMiniSplitConfig, OutdoorPerformanceModel};
use hares_input::hpxml::parse_hpxml_str;
use hares_input::{
    Building, EquipmentSpec, ZoneManifest, apply_manifest_mini_split_systems,
    parse_zone_manifest_str,
};
use hares_types::ZoneKey;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn defaults() -> hares_input::DefaultsStore {
    hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("shipped defaults load")
}

fn building() -> Building {
    let xml = std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("fixture reads");
    parse_hpxml_str(&xml).expect("fixture parses")
}

fn manifest_toml(cooling_rating: &str, heating_rating: &str) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[mini_split_systems]]
equipment = "MSHP-Manifest"
[mini_split_systems.outdoor]
pan_heater_w = 120.0
design_combination_ratio = 0.9
piping_correction_factor_cooling = 0.95
piping_correction_factor_heating = 0.96
[mini_split_systems.outdoor.cooling]
rating = {{ kind = "{cooling_rating}", value = 18.0 }}
rated_capacity_w = 8000.0
[mini_split_systems.outdoor.heating]
rating = {{ kind = "{heating_rating}", value = 9.0 }}
rated_capacity_w = 8000.0

[[mini_split_systems.heads]]
head_id = "h_liv"
zone_key = "living"
cooling_capacity_w = 4000.0
heating_capacity_w = 4200.0
rated_shr = 0.82
fan_power_w = 30.0
priority = 1
heating_setpoint_c = 20.5

[[mini_split_systems.heads]]
head_id = "h_bed"
zone_key = "bedroom"
cooling_capacity_w = 3000.0
heating_capacity_w = 3200.0
rated_shr = 0.8
fan_power_w = 25.0
priority = 2
"#
    )
}

fn materialize_with_building(manifest: &ZoneManifest, building: &Building) -> EquipmentSpec {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    apply_manifest_mini_split_systems(
        Some(manifest),
        building,
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect("the manifest mini-split system materializes");
    assert_eq!(specs.len(), 1);
    specs.into_iter().next().expect("one spec")
}

fn materialize(manifest: &ZoneManifest) -> EquipmentSpec {
    materialize_with_building(manifest, &building())
}

fn typed_config(spec: &EquipmentSpec) -> MultiHeadMiniSplitConfig {
    let config = spec.typed_config.as_ref().expect("resolved typed config");
    let ConfigPayload::Typed {
        type_name, data, ..
    } = &config.payload
    else {
        panic!("typed payload");
    };
    assert_eq!(type_name, "Multi Head Mini Split");
    serde_json::from_value(data.clone()).expect("payload deserializes")
}

#[test]
fn mini_split_systems_manifest_round_trips_through_json() {
    let manifest = parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest")
        .expect("the manifest parses");
    assert_eq!(manifest.mini_split_systems.len(), 1);
    let json = serde_json::to_string(&manifest).expect("manifest serializes");
    let reparsed = parse_zone_manifest_str(&json, "json manifest").expect("round-trip parses");
    assert_eq!(manifest, reparsed, "the manifest round-trips losslessly");
}

#[test]
fn manifest_estimator_counts_head_schedule_storage() {
    let mut manifest = parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest")
        .expect("the manifest parses");
    let base = manifest.estimated_memory_bytes();
    let windows = (0..4)
        .map(|index| {
            hares_types::TimeWindow::new(
                hares_types::DayFilter::Any,
                index * 60,
                index * 60 + 60,
                27.0,
            )
        })
        .collect::<Vec<_>>();
    let added_payload = windows.capacity() * std::mem::size_of::<hares_types::TimeWindow>();
    manifest.mini_split_systems[0].heads[1]
        .setpoint
        .cooling_setpoint_source = Some(hares_types::ScheduleSourceConfig::TimeWindows {
        windows,
        default: Some(26.0),
        seed: None,
    });
    manifest
        .validate()
        .expect("the scheduled head setpoint is valid");

    assert!(
        manifest.estimated_memory_bytes() >= base + added_payload,
        "the head's schedule-window allocation must be counted"
    );
}

#[test]
fn manifest_estimator_counts_multispeed_stage_and_curve_storage() {
    let mut manifest = parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest")
        .expect("the manifest parses");
    let base = manifest.estimated_memory_bytes();
    let stage_count = 4;
    let added_payload = stage_count * 2 * std::mem::size_of::<f64>()
        + stage_count * std::mem::size_of::<hares_equipment::HvacStageCurvesConfig>();
    manifest.mini_split_systems[0].outdoor.cooling.rating = None;
    manifest.mini_split_systems[0]
        .outdoor
        .cooling
        .rated_capacity_w = None;
    manifest.mini_split_systems[0]
        .outdoor
        .cooling
        .multispeed_stages = Some(
        serde_json::from_value(serde_json::json!({
            "stage_capacities_w": [1000.0, 2000.0, 3000.0, 4000.0],
            "stage_eirs": [0.4, 0.35, 0.3, 0.25],
            "curves": {
                "stages": [
                    { "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
                    { "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
                    { "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
                    { "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] }
                ]
            }
        }))
        .expect("a typed multispeed axis"),
    );
    manifest
        .validate()
        .expect("the multispeed stage and curve declaration is valid");

    assert!(
        manifest.estimated_memory_bytes() >= base + added_payload,
        "stage vectors and nested curve-stage storage must be counted"
    );
}

#[test]
fn manifest_estimator_counts_master_head_name_storage() {
    let mut manifest = parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest")
        .expect("the manifest parses");
    let base = manifest.estimated_memory_bytes();
    manifest.mini_split_systems[0].outdoor.mode_priority =
        Some(hares_equipment::ModePriority::MasterZone {
            master_head_id: "h_liv".to_string(),
        });
    manifest
        .validate()
        .expect("the existing head is a valid master");

    assert!(
        manifest.estimated_memory_bytes() >= base + "h_liv".len(),
        "the master-head name's heap allocation must be counted"
    );
}

#[test]
fn mini_split_systems_rejects_unknown_fields() {
    let base = manifest_toml("SEER2", "HSPF2");
    let cases = [
        (
            "system",
            base.replace(
                "equipment = \"MSHP-Manifest\"",
                "equipment = \"MSHP-Manifest\"\nunexpected_system_key = 1",
            ),
        ),
        (
            "outdoor",
            base.replace("pan_heater_w = 120.0", "pan_heater_w = 120.0\nunexpected_outdoor_key = 1"),
        ),
        (
            "axis",
            base.replace(
                "rated_capacity_w = 8000.0\n[mini_split_systems.outdoor.heating]",
                "rated_capacity_w = 8000.0\nunexpected_axis_key = 1\n[mini_split_systems.outdoor.heating]",
            ),
        ),
        (
            "head",
            base.replace("fan_power_w = 25.0", "fan_power_w = 25.0\nunexpected_head_key = 1"),
        ),
    ];
    for (name, text) in cases {
        assert_ne!(text, base, "{name}: mutation changed the document");
        let err = parse_zone_manifest_str(&text, "manifest")
            .expect_err("an unknown mini-split key fails closed");
        assert!(
            err.to_string().contains("unknown field") || err.to_string().contains("unexpected"),
            "{name}: got {err}"
        );
    }
}

#[test]
fn mini_split_systems_rejects_partial_fractions_and_invalid_bounds() {
    let base = manifest_toml("SEER2", "HSPF2");
    let fraction_err = parse_zone_manifest_str(
        &base.replace(
            "cooling_capacity_w = 4000.0",
            "cooling_capacity_w = 4000.0\nfraction_heat_load_served = 0.5",
        ),
        "manifest",
    )
    .expect_err("a partial fraction fails closed");
    assert!(
        fraction_err.to_string().contains("fraction") && fraction_err.to_string().contains("1.0"),
        "got: {fraction_err}"
    );
    let cases = [
        (
            "negative pan heater",
            base.replace("pan_heater_w = 120.0", "pan_heater_w = -1.0"),
        ),
        (
            "zero piping factor",
            base.replace(
                "piping_correction_factor_cooling = 0.95",
                "piping_correction_factor_cooling = 0.0",
            ),
        ),
        (
            "out-of-envelope design CR",
            base.replace(
                "design_combination_ratio = 0.9",
                "design_combination_ratio = 2.0",
            ),
        ),
        (
            "multi-compressor",
            base.replace(
                "pan_heater_w = 120.0",
                "pan_heater_w = 120.0\nnum_compressors = 2",
            ),
        ),
        (
            "heat recovery",
            base.replace(
                "pan_heater_w = 120.0",
                "pan_heater_w = 120.0\nheat_recovery = true",
            ),
        ),
        (
            "continuous fan",
            base.replace(
                "pan_heater_w = 120.0",
                "pan_heater_w = 120.0\ncontinuous_fan = true",
            ),
        ),
    ];
    for (name, text) in cases {
        assert_ne!(text, base, "{name}: mutation changed the document");
        assert!(
            parse_zone_manifest_str(&text, "manifest").is_err(),
            "{name}: invalid bound must fail closed"
        );
    }
}

#[test]
fn mini_split_systems_rejects_implausible_head_setpoints() {
    let base = manifest_toml("SEER2", "HSPF2");
    for (name, text) in [
        (
            "flat heating setpoint",
            base.replace("heating_setpoint_c = 20.5", "heating_setpoint_c = 68.0"),
        ),
        (
            "nested cooling setpoint",
            base.replace(
                "fan_power_w = 25.0",
                "fan_power_w = 25.0\nsetpoint = { cooling_setpoint_c = 68.0 }",
            ),
        ),
    ] {
        assert_ne!(text, base, "{name}: mutation changed the document");
        let err = parse_zone_manifest_str(&text, "manifest")
            .expect_err("an implausible head setpoint fails at the manifest boundary");
        assert!(
            err.to_string().contains("plausible setpoint band"),
            "{name}: got {err}"
        );
    }
}

#[test]
fn mini_split_systems_rejects_conflicting_flat_and_nested_head_setpoints() {
    let base = manifest_toml("SEER2", "HSPF2");
    let text = base.replace(
        "heating_setpoint_c = 20.5",
        "heating_setpoint_c = 20.5\nsetpoint = { heating_setpoint_c = 21.0 }",
    );
    assert_ne!(text, base);
    let err = parse_zone_manifest_str(&text, "manifest")
        .expect_err("duplicate flat and nested setpoints fail closed");
    assert!(err.to_string().contains("declare either"), "got {err}");
}

#[test]
fn mini_split_systems_rejects_flat_setpoint_with_nested_schedule_source() {
    let mut manifest = parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest")
        .expect("the base manifest parses");
    manifest.mini_split_systems[0].heads[0]
        .setpoint
        .heating_setpoint_source = Some(hares_types::ScheduleSourceConfig::Constant(21.0));

    let err = manifest
        .validate()
        .expect_err("a flat setpoint and nested schedule source are ambiguous");
    assert!(err.to_string().contains("declare either"), "got {err}");
}

#[test]
fn mini_split_systems_materialize_canonically_and_canonicalize_ductless_ratings() {
    let manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    let spec = materialize(&manifest);
    assert_eq!(spec.name, "Multi Head Mini Split");
    assert_eq!(spec.instance_name.as_deref(), Some("MSHP-Manifest"));
    assert_eq!(spec.system_id.as_deref(), Some("MSHP-Manifest"));
    assert!(spec.zone_key.is_none());
    assert_eq!(
        spec.head_zone_keys,
        vec![ZoneKey::from("bedroom"), ZoneKey::from("living")],
        "materialization sorts heads canonically by (ZoneId, head_id)"
    );
    let config = typed_config(&spec);
    assert_eq!(config.heads[0].head_id, "h_bed");
    assert_eq!(config.heads[1].head_id, "h_liv");
    assert_eq!(config.heads[1].setpoint.heating_setpoint_c, Some(20.5));
    assert_eq!(config.heads[1].setpoint.heating_setpoint_source, None);
    assert!((config.pan_heater_w - 120.0).abs() < 1e-12);

    // SEER2 and EER2 canonicalize with the ductless factors, so they resolve
    // bitwise identically to their canonical legacy-base ratings.
    let seer_canonical = materialize(
        &parse_zone_manifest_str(
            &manifest_toml("SEER", "HSPF").replace("value = 9.0", "value = 10.0"),
            "manifest",
        )
        .expect("parses"),
    );
    let seer_cfg = typed_config(&seer_canonical);
    match (&config.cooling, &seer_cfg.cooling) {
        (
            OutdoorPerformanceModel::MultispeedStages(seer2),
            OutdoorPerformanceModel::MultispeedStages(seer),
        ) => {
            assert_eq!(seer2.stage_eirs, seer.stage_eirs);
            assert_eq!(seer2.stage_capacities_w, seer.stage_capacities_w);
        }
        _ => panic!("expected multispeed stages"),
    }
    match (&config.heating, &seer_cfg.heating) {
        (
            OutdoorPerformanceModel::MultispeedStages(hspf2),
            OutdoorPerformanceModel::MultispeedStages(hspf),
        ) => {
            assert_eq!(hspf2.stage_eirs, hspf.stage_eirs);
            assert_eq!(hspf2.stage_capacities_w, hspf.stage_capacities_w);
        }
        _ => panic!("expected multispeed stages"),
    }

    let ducted_value = 18.0 / 0.95;
    let ducted_seer = materialize(
        &parse_zone_manifest_str(
            &manifest_toml("SEER", "HSPF2")
                .replace("value = 18.0", &format!("value = {ducted_value}")),
            "manifest",
        )
        .expect("parses"),
    );
    let ducted_cfg = typed_config(&ducted_seer);
    match (&config.cooling, &ducted_cfg.cooling) {
        (
            OutdoorPerformanceModel::MultispeedStages(seer2),
            OutdoorPerformanceModel::MultispeedStages(ducted),
        ) => {
            // A ducted SEER2 conversion would fold 18 SEER2 onto 18/0.95 SEER;
            // the ductless factor folds it onto 18 SEER, so the ladders differ.
            assert_ne!(
                seer2.stage_eirs, ducted.stage_eirs,
                "the ductless SEER2 factor is applied, not the ducted one"
            );
        }
        _ => panic!("expected multispeed stages"),
    }
}

#[test]
fn mini_split_systems_materialize_canonical_building_control_metadata() {
    let xml = std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("fixture reads")
    .replace(
        "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
        "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>",
    );
    assert!(xml.contains("<SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>"));
    let building = parse_hpxml_str(&xml).expect("the bedroom profile is inverted");
    let manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    let spec = materialize_with_building(&manifest, &building);
    let config = spec.typed_config.as_ref().expect("typed config");
    assert!(
        config.setpoints_reconciled.is_some(),
        "the canonical bedroom head's reconciliation metadata survives materialization"
    );
    assert!(spec.parameters.get("setpoints_reconciled").is_some());
}

#[test]
fn mini_split_systems_materialize_explicit_vrf_curve_axes() {
    let toml = manifest_toml("SEER2", "HSPF2")
        .replace(
            "rating = { kind = \"SEER2\", value = 18.0 }\nrated_capacity_w = 8000.0",
            "vrf_sys_curve = { rated_capacity_w = 8000.0, rated_eir = 0.3 }",
        )
        .replace(
            "rating = { kind = \"HSPF2\", value = 9.0 }\nrated_capacity_w = 8000.0",
            "vrf_sys_curve = { rated_capacity_w = 8000.0, rated_eir = 0.4 }",
        );
    let manifest = parse_zone_manifest_str(&toml, "manifest").expect("the VRF manifest parses");
    let config = typed_config(&materialize(&manifest));

    match (&config.cooling, &config.heating) {
        (
            OutdoorPerformanceModel::VrfSysCurve(cooling),
            OutdoorPerformanceModel::VrfSysCurve(heating),
        ) => {
            assert_eq!(cooling.rated_capacity_w, 8000.0);
            assert_eq!(cooling.rated_eir, 0.3);
            assert_eq!(heating.rated_capacity_w, 8000.0);
            assert_eq!(heating.rated_eir, 0.4);
        }
        _ => panic!("expected explicit VRF curve axes"),
    }
}

#[test]
fn mini_split_systems_eer2_rating_canonicalizes_ductless_then_fails_closed_when_no_eer_family_exists()
 {
    let manifest = parse_zone_manifest_str(
        &manifest_toml("SEER2", "HSPF2").replace(
            "{ kind = \"SEER2\", value = 18.0 }",
            "{ kind = \"EER2\", value = 15.0 }",
        ),
        "manifest",
    )
    .expect("the EER2 manifest parses");
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    let err = apply_manifest_mini_split_systems(
        Some(&manifest),
        &building(),
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect_err("the shipped MSHP defaults carry no EER family");
    let message = err.to_string();
    assert!(
        message.contains("EER 15") && !message.contains("EER2 15"),
        "the failure names the ductless-canonicalized EER 15 lookup, not raw EER2: {message}"
    );
    assert!(specs.is_empty());
    assert!(warnings.is_empty());
}

#[test]
fn mini_split_systems_materialization_rejects_duplicate_identity_and_stages_atomically() {
    let manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    let mut specs = vec![EquipmentSpec {
        name: "PV".to_string(),
        instance_name: Some("MSHP-Manifest".to_string()),
        fuel_type: hares_types::FuelType::Electric,
        parameters: serde_json::Map::new(),
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config: None,
        system_id: Some("MSHP-Manifest".to_string()),
        zone_key: None,
        head_zone_keys: Vec::new(),
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
    }];
    let mut warnings = vec![hares_types::Warning::new("test", "sentinel")];
    let specs_before = specs.clone();
    let warnings_before = warnings.clone();
    let err = apply_manifest_mini_split_systems(
        Some(&manifest),
        &building(),
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect_err("a duplicate identity fails closed");
    assert!(
        err.to_string()
            .contains("duplicates an existing equipment identity"),
        "got {err}"
    );
    assert_eq!(
        specs, specs_before,
        "failed materialization leaves specs untouched"
    );
    assert_eq!(
        warnings, warnings_before,
        "failed materialization leaks no warnings"
    );

    // A first entry that would have succeeded and a second that references a
    // zone missing from the building leaves specs and warnings untouched.
    let two_entries = manifest_toml("SEER2", "HSPF2")
        .replace(
            "[[zones]]\nkey = \"bedroom\"",
            "[[zones]]\nkey = \"closet\"\nkind = \"indoor\"\nconditioning = \"conditioned\"\nfloor_area_m2 = 1.0\nvolume_m3 = 2.5\n\n[[zones]]\nkey = \"bedroom\"",
        )
        .replace(
            "[[mini_split_systems]]",
            "[[mini_split_systems]]\nequipment = \"First\"\n[mini_split_systems.outdoor]\n[mini_split_systems.outdoor.cooling]\nrating = { kind = \"SEER2\", value = 18.0 }\nrated_capacity_w = 8000.0\n[mini_split_systems.outdoor.heating]\nrating = { kind = \"HSPF2\", value = 9.0 }\nrated_capacity_w = 8000.0\n[[mini_split_systems.heads]]\nhead_id = \"f1\"\nzone_key = \"living\"\ncooling_capacity_w = 3000.0\nheating_capacity_w = 3000.0\nrated_shr = 0.8\nfan_power_w = 20.0\n[[mini_split_systems.heads]]\nhead_id = \"f2\"\nzone_key = \"bedroom\"\ncooling_capacity_w = 3000.0\nheating_capacity_w = 3000.0\nrated_shr = 0.8\nfan_power_w = 20.0\n\n[[mini_split_systems]]",
        )
        .replace(
            "head_id = \"h_bed\"\nzone_key = \"bedroom\"",
            "head_id = \"h_bed\"\nzone_key = \"closet\"",
        );
    let two_manifest = parse_zone_manifest_str(&two_entries, "manifest")
        .expect("manifest validation accepts a declared but unbuilt zone");
    let mut specs = Vec::new();
    let mut warnings = vec![hares_types::Warning::new("test", "sentinel")];
    let err = apply_manifest_mini_split_systems(
        Some(&two_manifest),
        &building(),
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect_err("the second entry's unknown building zone fails closed");
    assert!(
        err.to_string().contains("unknown zone") || err.to_string().contains("closet"),
        "got {err}"
    );
    assert!(
        specs.is_empty(),
        "staged materialization leaves no partial spec behind"
    );
    assert_eq!(
        warnings,
        vec![hares_types::Warning::new("test", "sentinel")],
        "no warning from the materialized head leaks on failure"
    );
}

#[test]
fn apply_manifest_mini_split_systems_rejects_unvalidated_empty_head_list() {
    let mut manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    manifest.mini_split_systems[0].heads.clear();

    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    let err = apply_manifest_mini_split_systems(
        Some(&manifest),
        &building(),
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect_err("an unvalidated zero-head manifest must return a typed error, not panic");
    assert!(
        err.to_string().contains("head"),
        "error should explain the head-count violation: {err}"
    );
    assert!(specs.is_empty());
}

#[test]
fn manifest_autosize_flags_must_match_the_declared_capacities() {
    let contradictory = manifest_toml("SEER2", "HSPF2").replace(
        "pan_heater_w = 120.0",
        "pan_heater_w = 120.0\nautosize_heating = true",
    );
    let err = parse_zone_manifest_str(&contradictory, "manifest")
        .expect_err("autosize=true beside explicit capacities must fail closed");
    assert!(
        err.to_string().contains("contradicts"),
        "error names the contradiction: {err}"
    );

    let consistent = manifest_toml("SEER2", "HSPF2").replace(
        "pan_heater_w = 120.0",
        "pan_heater_w = 120.0\nautosize_heating = false",
    );
    let manifest = parse_zone_manifest_str(&consistent, "manifest").expect("parses");
    let spec = materialize(&manifest);
    let table = hares_input::multi_head_stage_table_from_spec(&spec)
        .expect("stage table extracts")
        .expect("multi-head spec");
    assert!(
        !table.heating.autosize && !table.cooling.autosize,
        "explicit capacities report autosize provenance false"
    );
}

#[test]
fn manifest_autosized_capacities_report_autosize_provenance_true() {
    let autosized_headers = manifest_toml("SEER2", "HSPF2")
        .replace("cooling_capacity_w = 4000.0\n", "")
        .replace("heating_capacity_w = 4200.0\n", "")
        .replace("cooling_capacity_w = 3000.0\n", "")
        .replace("heating_capacity_w = 3200.0\n", "");
    let manifest = parse_zone_manifest_str(&autosized_headers, "manifest").expect("parses");
    let spec = materialize(&manifest);
    let table = hares_input::multi_head_stage_table_from_spec(&spec)
        .expect("stage table extracts")
        .expect("multi-head spec");
    assert!(table.heating.autosize && table.cooling.autosize);
}

#[test]
fn manifest_rejects_stage_shrs_and_flow_fraction_curves() {
    let stage_shrs = manifest_toml("SEER2", "HSPF2").replace(
        "[mini_split_systems.outdoor.cooling]\nrating = { kind = \"SEER2\", value = 18.0 }\nrated_capacity_w = 8000.0",
        r#"[mini_split_systems.outdoor.cooling]
multispeed_stages = { stage_capacities_w = [2000.0, 4000.0, 6000.0, 8000.0], stage_eirs = [0.3, 0.28, 0.26, 0.25], stage_shrs = [0.85, 0.8, 0.75, 0.7] }"#,
    );
    let err = parse_zone_manifest_str(&stage_shrs, "manifest")
        .expect_err("stage_shrs is not a multi-head axis field");
    assert!(err.to_string().contains("stage_shrs"), "{err}");

    let flow_bounds = manifest_toml("SEER2", "HSPF2").replace(
        "[mini_split_systems.outdoor.cooling]\nrating = { kind = \"SEER2\", value = 18.0 }\nrated_capacity_w = 8000.0",
        r#"[mini_split_systems.outdoor.cooling]
multispeed_stages = { stage_capacities_w = [2000.0, 4000.0, 6000.0, 8000.0], stage_eirs = [0.3, 0.28, 0.26, 0.25], curves = { stages = [{}], bounds = { ff_min = 0.6, ff_max = 1.2 } } }"#,
    );
    let err = parse_zone_manifest_str(&flow_bounds, "manifest")
        .expect_err("flow-fraction bounds are not supported on a multi-head axis");
    assert!(err.to_string().contains("flow-fraction"), "{err}");
}

#[test]
fn manifest_materialization_rejects_conflicting_per_head_controllers() {
    let xml = std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("fixture reads");
    let conventional = "<ConnectedDevice><IsConnected>false</IsConnected></ConnectedDevice>";
    let smart = "<ConnectedDevice><IsConnected>true</IsConnected><DemandResponseCapability>false</DemandResponseCapability></ConnectedDevice>";
    let xml = xml
        .replace(
            "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>",
            &format!(
                "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            {conventional}"
            ),
        )
        .replace(
            "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>",
            &format!(
                "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            {smart}"
            ),
        );
    let building = parse_hpxml_str(&xml).expect("the conflicting-control fixture parses");
    let manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    let err = apply_manifest_mini_split_systems(
        Some(&manifest),
        &building,
        &mut specs,
        &defaults(),
        &mut warnings,
    )
    .expect_err("conflicting per-head controllers must fail closed");
    assert!(
        err.to_string().contains("hvac_controller") && err.to_string().contains("conflicting"),
        "{err}"
    );
    assert!(specs.is_empty());
}

#[test]
fn manifest_mini_split_with_unbound_hpxml_control_and_manifest_zone_setpoints_resolves() {
    let xml = std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("fixture reads");
    let living_control = "          <HVACControl>\n            <SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    assert!(xml.contains(living_control));
    let bound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    let unbound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <ConnectedDevice>\n              <IsConnected>true</IsConnected>\n              <DemandResponseCapability>false</DemandResponseCapability>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>75</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    assert!(xml.contains(bound_bedroom));
    let unbound_xml = xml
        .replace(living_control, "")
        .replace(bound_bedroom, unbound_bedroom);
    assert_ne!(unbound_xml, xml, "the unbound control was installed");
    let manifest =
        parse_zone_manifest_str(&manifest_toml("SEER2", "HSPF2"), "manifest").expect("parses");
    let mut building = parse_hpxml_str(&unbound_xml).expect("xml parses");
    hares_input::apply_zone_manifest(&mut building, &manifest).expect("manifest overlay applies");
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    let result = apply_manifest_mini_split_systems(
        Some(&manifest),
        &building,
        &mut specs,
        &defaults(),
        &mut warnings,
    );
    result.expect(
        "an unbound legacy HVACControl replaced by manifest zone setpoints must resolve for manifest mini_split_systems",
    );
    assert_eq!(specs.len(), 1);
    let spec = &specs[0];
    assert!(
        spec.parameters.get("hvac_controller").is_none(),
        "the skipped unbound control's controller metadata must not leak into the manifest composite: {:?}",
        spec.parameters.get("hvac_controller")
    );
    assert!(
        spec.parameters.get("setpoints_reconciled").is_none(),
        "the skipped unbound control's reconciliation metadata must not leak into the manifest composite: {:?}",
        spec.parameters.get("setpoints_reconciled")
    );
    let config = spec.typed_config.as_ref().expect("resolved typed config");
    assert_eq!(
        config.hvac_controller,
        hares_types::HvacControllerMetadata::default(),
        "the skipped unbound control must not declare the manifest composite controller"
    );
    assert!(
        config.setpoints_reconciled.is_none(),
        "the skipped unbound control must not reconcile manifest composite setpoints"
    );
}
