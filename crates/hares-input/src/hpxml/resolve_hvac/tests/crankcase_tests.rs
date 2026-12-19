//! HPXML crankcase ownership, parsing, and compressor-pair resolution tests.

use super::*;

fn hp_crankcase_xml(
    id: Option<&str>,
    heat_pump_type: &str,
    heat_fraction: Option<&str>,
    cool_fraction: Option<&str>,
    extra: &str,
) -> String {
    let id = id
        .map(|id| format!("<SystemIdentifier id=\"{id}\"/>"))
        .unwrap_or_default();
    let heat = heat_fraction
        .map(|f| format!("<FractionHeatLoadServed>{f}</FractionHeatLoadServed>"))
        .unwrap_or_default();
    let cool = cool_fraction
        .map(|f| format!("<FractionCoolLoadServed>{f}</FractionCoolLoadServed>"))
        .unwrap_or_default();
    format!(
        r#"<HeatPump>
            {id}
            <HeatPumpType>{heat_pump_type}</HeatPumpType>
            <HeatPumpFuel>electricity</HeatPumpFuel>
            <HeatingCapacity>18000</HeatingCapacity>
            <CoolingCapacity>18000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
            <BackupType>integrated</BackupType>
            <BackupSystemFuel>electricity</BackupSystemFuel>
            <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
            <BackupHeatingCapacity>10000</BackupHeatingCapacity>
            {heat}
            {cool}
            {extra}
        </HeatPump>"#
    )
}

fn resolve_hp_specs(hp_xml: &str) -> Vec<EquipmentSpec> {
    let systems = format!("<HVAC><HVACPlant>{hp_xml}</HVACPlant></HVAC>");
    resolve_systems(&systems).expect("heat pump systems resolve")
}

fn hp_heater_config_by_id(specs: &[EquipmentSpec], id: &str) -> HeatPumpHeaterConfig {
    specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some(id) && spec.name.ends_with("Heater"))
        .unwrap_or_else(|| panic!("missing heater spec {id}"))
        .typed_config
        .as_ref()
        .expect("heater typed config")
        .typed()
        .expect("HeatPumpHeaterConfig")
}

fn hp_cooler_config_by_id(specs: &[EquipmentSpec], id: &str) -> HeatPumpCoolerConfig {
    specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some(id) && spec.name.ends_with("Cooler"))
        .unwrap_or_else(|| panic!("missing cooler spec {id}"))
        .typed_config
        .as_ref()
        .expect("cooler typed config")
        .typed()
        .expect("HeatPumpCoolerConfig")
}

#[test]
fn crankcase_ownership_and_threshold_matrix_resolves() {
    struct Case {
        hp_type: &'static str,
        heat_fraction: Option<&'static str>,
        cool_fraction: Option<&'static str>,
        heater_w: f64,
        heater_threshold: Option<f64>,
        cooler_w: f64,
        cooler_threshold: Option<f64>,
        pair_id: Option<&'static str>,
    }
    let cases = [
        Case {
            hp_type: "air-to-air",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("1.0"),
            heater_w: 50.0,
            heater_threshold: Some(10.0),
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: Some("hp1"),
        },
        Case {
            hp_type: "air-to-air",
            heat_fraction: None,
            cool_fraction: None,
            heater_w: 50.0,
            heater_threshold: Some(10.0),
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: Some("hp1"),
        },
        Case {
            hp_type: "mini-split",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("1.0"),
            heater_w: 15.0,
            heater_threshold: Some(0.0),
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: Some("hp1"),
        },
        Case {
            hp_type: "air-to-air",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("0.0"),
            heater_w: 50.0,
            heater_threshold: Some(10.0),
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: None,
        },
        Case {
            hp_type: "mini-split",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("0.0"),
            heater_w: 15.0,
            heater_threshold: Some(0.0),
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: None,
        },
        Case {
            hp_type: "air-to-air",
            heat_fraction: Some("0.0"),
            cool_fraction: Some("1.0"),
            heater_w: 0.0,
            heater_threshold: None,
            cooler_w: 50.0,
            cooler_threshold: Some(10.0),
            pair_id: None,
        },
        Case {
            hp_type: "mini-split",
            heat_fraction: Some("0.0"),
            cool_fraction: Some("1.0"),
            heater_w: 0.0,
            heater_threshold: None,
            cooler_w: 15.0,
            cooler_threshold: Some(0.0),
            pair_id: None,
        },
        Case {
            hp_type: "ground-to-air",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("1.0"),
            heater_w: 0.0,
            heater_threshold: None,
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: Some("hp1"),
        },
        Case {
            hp_type: "water-to-air",
            heat_fraction: Some("1.0"),
            cool_fraction: Some("1.0"),
            heater_w: 0.0,
            heater_threshold: None,
            cooler_w: 0.0,
            cooler_threshold: None,
            pair_id: Some("hp1"),
        },
    ];
    for case in cases {
        let specs = resolve_hp_specs(&hp_crankcase_xml(
            Some("hp1"),
            case.hp_type,
            case.heat_fraction,
            case.cool_fraction,
            "",
        ));
        let heater = hp_heater_config_by_id(&specs, "hp1");
        let cooler = hp_cooler_config_by_id(&specs, "hp1");
        assert_eq!(
            heater.crankcase_heater_w,
            Some(case.heater_w),
            "{} {:?}/{:?}: heater crankcase watts",
            case.hp_type,
            case.heat_fraction,
            case.cool_fraction
        );
        assert_eq!(
            heater.crankcase_heater_threshold_c, case.heater_threshold,
            "{} {:?}/{:?}: heater threshold",
            case.hp_type, case.heat_fraction, case.cool_fraction
        );
        assert_eq!(
            cooler.crankcase_heater_w,
            Some(case.cooler_w),
            "{} {:?}/{:?}: cooler crankcase watts",
            case.hp_type,
            case.heat_fraction,
            case.cool_fraction
        );
        assert_eq!(
            cooler.crankcase_heater_threshold_c, case.cooler_threshold,
            "{} {:?}/{:?}: cooler threshold",
            case.hp_type, case.heat_fraction, case.cool_fraction
        );
        assert_eq!(
            heater.common.compressor_pair_id.as_deref(),
            case.pair_id,
            "{} {:?}/{:?}: heater pair id",
            case.hp_type,
            case.heat_fraction,
            case.cool_fraction
        );
        assert_eq!(
            cooler.common.compressor_pair_id.as_deref(),
            case.pair_id,
            "{} {:?}/{:?}: cooler pair id",
            case.hp_type,
            case.heat_fraction,
            case.cool_fraction
        );
    }
}

#[test]
fn cooling_system_crankcase_defaults_and_overrides_resolve() {
    let mini_split = r#"<CoolingSystem>
        <SystemIdentifier id="mshp1"/>
        <CoolingSystemType>mini-split</CoolingSystemType>
        <CoolingSystemFuel>electricity</CoolingSystemFuel>
        <CoolingCapacity>12000.0</CoolingCapacity>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
        <FractionCoolLoadServed>0.3</FractionCoolLoadServed>
    </CoolingSystem>"#;
    let systems = format!(
        "<HVAC><HVACPlant><PrimarySystems><PrimaryCoolingSystem idref=\"ac1\"/></PrimarySystems>{}{}{}</HVACPlant></HVAC>",
        central_ac_system_xml("ac1", None, "0.4"),
        room_ac_system_xml("rac1", "0.3"),
        mini_split,
    );
    let specs = resolve_systems(&systems).expect("cooling systems resolve");
    let ac: CentralAirConditionerConfig = specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some("ac1"))
        .expect("ac1")
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("CentralAirConditionerConfig");
    assert_eq!(ac.crankcase_heater_w, Some(50.0));
    assert_eq!(ac.crankcase_heater_threshold_c, Some(12.78));

    let rac: RoomAcConfig = specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some("rac1"))
        .expect("rac1")
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("RoomAcConfig");
    assert_eq!(rac.crankcase_heater_w, Some(0.0));

    let mshp: HeatPumpCoolerConfig = specs
        .iter()
        .find(|spec| spec.name == "MSHP Cooler")
        .expect("MSHP Cooler")
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("HeatPumpCoolerConfig");
    assert_eq!(mshp.crankcase_heater_w, Some(15.0));
    assert_eq!(mshp.crankcase_heater_threshold_c, Some(0.0));

    let room_override = resolve_systems(&format!(
        "<HVAC><HVACPlant>{}</HVACPlant></HVAC>",
        room_ac_system_xml("rac2", "1.0").replace(
            "</CoolingSystem>",
            "<CrankcaseHeaterWatts>25</CrankcaseHeaterWatts></CoolingSystem>"
        )
    ))
    .expect("room AC override resolves");
    let rac: RoomAcConfig = room_override[0]
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("RoomAcConfig");
    assert_eq!(rac.crankcase_heater_w, Some(25.0));
}

#[test]
fn programmatic_central_ac_resolution_preserves_direct_crankcase_configuration() {
    let resolve = |params: Map<String, Value>| {
        let mut spec = build_spec(
            "Air Conditioner".to_string(),
            FuelType::Electric,
            params,
            &DefaultsStore::empty(),
        );
        resolve_dx_spec_with_defaults(&mut spec, &DefaultsStore::empty(), &mut Vec::new())
            .expect("programmatic central AC resolves");
        spec.typed_config
            .as_ref()
            .expect("resolved typed config")
            .typed::<CentralAirConditionerConfig>()
            .expect("CentralAirConditionerConfig")
    };
    let mut base = Map::new();
    base.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    base.insert("eir".to_string(), json!(0.25));
    base.insert("zone_id".to_string(), json!(1));

    let direct_default = resolve(base.clone());
    assert_eq!(direct_default.crankcase_heater_w, Some(50.0));
    assert_eq!(
        direct_default.crankcase_heater_threshold_c,
        Some(hares_equipment::hvac::crankcase::DEFAULT_CRANKCASE_HEATER_THRESHOLD_C),
        "programmatic resolution must preserve the direct 12.8 C default, not the HPXML value"
    );

    base.insert("crankcase_heater_w".to_string(), json!(75.0));
    base.insert("crankcase_heater_threshold_c".to_string(), json!(4.5));
    base.insert(
        "crankcase_capacity_curve_coeffs".to_string(),
        json!([1.0, 0.1, -0.01]),
    );
    let explicit = resolve(base);
    assert_eq!(explicit.crankcase_heater_w, Some(75.0));
    assert_eq!(explicit.crankcase_heater_threshold_c, Some(4.5));
    assert_eq!(
        explicit.crankcase_capacity_curve_coeffs,
        Some([1.0, 0.1, -0.01])
    );
}

#[test]
fn cooling_system_crankcase_rejects_negative_and_non_finite_values() {
    for extra in [
        "<CrankcaseHeaterWatts>-1</CrankcaseHeaterWatts>",
        "<CrankcaseHeaterWatts>NaN</CrankcaseHeaterWatts>",
        "<CrankcaseHeaterWatts>inf</CrankcaseHeaterWatts>",
        "<extension><CrankcaseHeaterPowerWatts>-5</CrankcaseHeaterPowerWatts></extension>",
        "<extension><CrankcaseHeaterPowerWatts>NaN</CrankcaseHeaterPowerWatts></extension>",
    ] {
        let cooling = central_ac_system_xml("ac1", None, "1.0")
            .replace("</CoolingSystem>", &format!("{extra}</CoolingSystem>"));
        let systems = format!("<HVAC><HVACPlant>{cooling}</HVACPlant></HVAC>");
        let err = resolve_systems(&systems)
            .expect_err("negative or non-finite crankcase watts must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("CrankcaseHeater"),
            "error for {extra} must name the crankcase element, got: {message}"
        );
    }
}

#[test]
fn heat_pump_crankcase_extension_and_direct_fallback_parse() {
    let extension =
        r#"<extension><CrankcaseHeaterPowerWatts>125</CrankcaseHeaterPowerWatts></extension>"#;
    let specs = resolve_hp_specs(&hp_crankcase_xml(
        Some("hp1"),
        "air-to-air",
        Some("1.0"),
        Some("1.0"),
        extension,
    ));
    let heater = hp_heater_config_by_id(&specs, "hp1");
    assert_eq!(heater.crankcase_heater_w, Some(125.0));
    assert_eq!(heater.crankcase_heater_threshold_c, Some(10.0));

    let direct = "<CrankcaseHeaterWatts>75</CrankcaseHeaterWatts>";
    let specs = resolve_hp_specs(&hp_crankcase_xml(
        Some("hp1"),
        "mini-split",
        Some("1.0"),
        Some("1.0"),
        direct,
    ));
    let heater = hp_heater_config_by_id(&specs, "hp1");
    assert_eq!(heater.crankcase_heater_w, Some(75.0));
    assert_eq!(heater.crankcase_heater_threshold_c, Some(0.0));

    let cooling_only = resolve_hp_specs(&hp_crankcase_xml(
        Some("hp1"),
        "air-to-air",
        Some("0.0"),
        Some("1.0"),
        direct,
    ));
    let cooler = hp_cooler_config_by_id(&cooling_only, "hp1");
    assert_eq!(cooler.crankcase_heater_w, Some(75.0));
    assert_eq!(cooler.crankcase_heater_threshold_c, Some(10.0));
    let heater = hp_heater_config_by_id(&cooling_only, "hp1");
    assert_eq!(heater.crankcase_heater_w, Some(0.0));
}

#[test]
fn heat_pump_crankcase_rejects_negative_and_non_finite_values() {
    for extra in [
        "<CrankcaseHeaterWatts>-1</CrankcaseHeaterWatts>",
        "<CrankcaseHeaterWatts>NaN</CrankcaseHeaterWatts>",
        "<CrankcaseHeaterWatts>inf</CrankcaseHeaterWatts>",
        "<extension><CrankcaseHeaterPowerWatts>-5</CrankcaseHeaterPowerWatts></extension>",
        "<extension><CrankcaseHeaterPowerWatts>NaN</CrankcaseHeaterPowerWatts></extension>",
    ] {
        let systems = format!(
            "<HVAC><HVACPlant>{}</HVACPlant></HVAC>",
            hp_crankcase_xml(Some("hp1"), "air-to-air", Some("1.0"), Some("1.0"), extra)
        );
        let err = resolve_systems(&systems)
            .expect_err("negative or non-finite crankcase watts must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("CrankcaseHeater"),
            "error for {extra} must name the crankcase element, got: {message}"
        );
    }
}

#[test]
fn source_loop_heat_pump_rejects_explicit_crankcase_heater() {
    let systems = format!(
        "<HVAC><HVACPlant>{}</HVACPlant></HVAC>",
        hp_crankcase_xml(
            Some("hp1"),
            "ground-to-air",
            Some("1.0"),
            Some("1.0"),
            "<CrankcaseHeaterWatts>25</CrankcaseHeaterWatts>"
        )
    );
    let err = resolve_systems(&systems)
        .expect_err("a positive crankcase heater on a source-loop pump must fail");
    assert!(
        err.to_string().contains("crankcase"),
        "error must name the crankcase heater, got: {err}"
    );
}

#[test]
fn paired_heat_pumps_stamp_distinct_compressor_pair_ids_and_survive_rebuild() {
    let xml = format!(
        "{}{}",
        hp_crankcase_xml(Some("hp_a"), "air-to-air", Some("0.5"), Some("0.5"), ""),
        hp_crankcase_xml(Some("hp_b"), "mini-split", Some("0.5"), Some("0.5"), ""),
    );
    let systems = format!(
        "<HVAC><HVACPlant><PrimarySystems><PrimaryHeatingSystem idref=\"hp_a\"/><PrimaryCoolingSystem idref=\"hp_a\"/></PrimarySystems>{xml}</HVACPlant></HVAC>"
    );
    let specs = resolve_systems(&systems).expect("two heat pumps resolve");
    let heater_a = hp_heater_config_by_id(&specs, "hp_a");
    let cooler_a = hp_cooler_config_by_id(&specs, "hp_a");
    let heater_b = hp_heater_config_by_id(&specs, "hp_b");
    let cooler_b = hp_cooler_config_by_id(&specs, "hp_b");
    assert_eq!(heater_a.common.compressor_pair_id.as_deref(), Some("hp_a"));
    assert_eq!(cooler_a.common.compressor_pair_id.as_deref(), Some("hp_a"));
    assert_eq!(heater_b.common.compressor_pair_id.as_deref(), Some("hp_b"));
    assert_eq!(cooler_b.common.compressor_pair_id.as_deref(), Some("hp_b"));

    for (id, name) in [("hp_a", "ASHP Heater"), ("hp_a", "ASHP Cooler")] {
        let spec = specs
            .iter()
            .find(|spec| spec.system_id.as_deref() == Some(id) && spec.name == name)
            .expect("spec");
        let rebuilt =
            rebuild_hvac_typed_config(&spec.name, &spec.parameters, &DuctDseParams::default())
                .expect("rebuild succeeds");
        if name.ends_with("Heater") {
            let cfg: HeatPumpHeaterConfig = rebuilt.typed().expect("heater");
            assert_eq!(cfg.common.compressor_pair_id.as_deref(), Some(id));
            assert_eq!(cfg.crankcase_heater_w, Some(50.0));
            assert_eq!(cfg.crankcase_heater_threshold_c, Some(10.0));
        } else {
            let cfg: HeatPumpCoolerConfig = rebuilt.typed().expect("cooler");
            assert_eq!(cfg.common.compressor_pair_id.as_deref(), Some(id));
            assert_eq!(cfg.crankcase_heater_w, Some(0.0));
            assert_eq!(cfg.crankcase_heater_threshold_c, None);
        }
    }
}

#[test]
fn paired_heat_pump_without_identifier_gets_deterministic_pair_key() {
    let specs = resolve_hp_specs(&hp_crankcase_xml(
        None,
        "air-to-air",
        Some("1.0"),
        Some("1.0"),
        "",
    ));
    let heaters: Vec<&EquipmentSpec> = specs
        .iter()
        .filter(|spec| spec.name == "ASHP Heater")
        .collect();
    let coolers: Vec<&EquipmentSpec> = specs
        .iter()
        .filter(|spec| spec.name == "ASHP Cooler")
        .collect();
    assert_eq!(heaters.len(), 1);
    assert_eq!(coolers.len(), 1);
    let heater: HeatPumpHeaterConfig = heaters[0]
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("heater");
    let cooler: HeatPumpCoolerConfig = coolers[0]
        .typed_config
        .as_ref()
        .expect("typed")
        .typed()
        .expect("cooler");
    assert_eq!(
        heater.common.compressor_pair_id.as_deref(),
        Some("hpxml_heat_pump_0")
    );
    assert_eq!(
        cooler.common.compressor_pair_id.as_deref(),
        Some("hpxml_heat_pump_0")
    );
}

#[test]
fn blank_compressor_pair_id_fails_config_validation() {
    for (name, is_mini_split) in [("ASHP Heater", false), ("MSHP Cooler", true)] {
        let mut params = Map::new();
        params.insert("zone_id".to_string(), json!(1));
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert("efficiency_hspf".to_string(), json!(8.5));
        params.insert("compressor_pair_id".to_string(), json!("   "));
        let ec = if name.ends_with("Heater") {
            try_build_heat_pump_heater_config(name, &params, &DuctDseParams::default(), false)
                .expect("heater config builds")
        } else {
            try_build_heat_pump_cooler_config(
                name,
                &params,
                &DuctDseParams::default(),
                is_mini_split,
            )
            .expect("cooler config builds")
        };
        let validation = if name.ends_with("Heater") {
            ec.typed::<HeatPumpHeaterConfig>()
                .expect("typed heater")
                .validate()
        } else {
            ec.typed::<HeatPumpCoolerConfig>()
                .expect("typed cooler")
                .validate()
        };
        let err = validation.expect_err("whitespace-only compressor_pair_id must fail");
        assert!(
            err.to_string().contains("compressor_pair_id"),
            "{name}: error must name compressor_pair_id, got: {err}"
        );
    }
}
