use super::*;

// ===========================================================================
// HPXML DuctLocation routing through real fixtures
// ===========================================================================

fn parse_ochre_sample(sample: &str) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples")
        .join(sample);
    parse_hpxml(&path).unwrap_or_else(|e| panic!("{sample} should parse: {e:?}"))
}

/// The resolved heating and cooling duct leakage fractions a fixture's
/// unconditioned ducts carry through the real parse-to-resolve path, with the
/// resolved equipment capacities that set the fan flows.
struct DuctLeakage {
    heating_supply: Option<f64>,
    heating_return: Option<f64>,
    heating_capacity_w: f64,
    cooling_supply: Option<f64>,
    cooling_return: Option<f64>,
    cooling_capacity_w: f64,
}

fn resolve_duct_leakage(building: &hares_input::Building) -> DuctLeakage {
    use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
    use hares_equipment::hvac::heating_config::GasFurnaceConfig;

    let specs = resolve_equipment(
        building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the building must resolve");
    let furnace = specs
        .iter()
        .find(|spec| spec.name == "Gas Furnace")
        .expect("the building must resolve a gas furnace");
    let furnace_cfg: GasFurnaceConfig = furnace
        .typed_config
        .as_ref()
        .expect("the gas furnace must carry a typed config")
        .typed()
        .expect("the gas furnace typed config must deserialize");
    let ac = specs
        .iter()
        .find(|spec| spec.name == "Air Conditioner")
        .expect("the building must resolve a central AC");
    let ac_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("the central AC must carry a typed config")
        .typed()
        .expect("the central AC typed config must deserialize");

    DuctLeakage {
        heating_supply: furnace_cfg.ducts.duct_supply_leakage_frac,
        heating_return: furnace_cfg.ducts.duct_return_leakage_frac,
        heating_capacity_w: furnace
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("the gas furnace must carry a resolved heating capacity"),
        cooling_supply: ac_cfg.duct.duct_supply_leakage_frac,
        cooling_return: ac_cfg.duct.duct_return_leakage_frac,
        cooling_capacity_w: ac
            .parameters
            .get("cooling_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("the central AC must carry a resolved cooling capacity"),
    }
}

/// The fan flow the ASHRAE 152 DSE path derives from a capacity at the given
/// nominal airflow (350 CFM/ton heating, 400 CFM/ton cooling).
fn fan_flow_cfm(capacity_w: f64, cfm_per_ton: f64) -> f64 {
    use hares_physics::constants::{CFM_TO_M3_S, W_PER_TON};
    capacity_w * (cfm_per_ton * CFM_TO_M3_S / W_PER_TON) / CFM_TO_M3_S
}

/// A copy of the building with every `CFM25` duct measurement replaced by the
/// equivalent dimensionless fraction for `fan_flow_cfm`, leaving the duct
/// geometry and routing untouched.
fn cfm25_as_direct_fraction(
    building: &hares_input::Building,
    fan_flow_cfm: f64,
) -> hares_input::Building {
    let mut equivalent = building.clone();
    for zone in &mut equivalent.zones {
        for duct in &mut zone.duct_systems {
            if let Some(cfm25) = duct.leakage_cfm25.take() {
                duct.leakage_fraction = Some(cfm25 / fan_flow_cfm);
            }
        }
    }
    equivalent
}

/// `living space` is HPXML's standard label for ducts in the conditioned
/// space. They attach to the conditioned zone with no duct warning, so they
/// are not routed to a fabricated zone and silently dropped.
#[test]
fn multifamily_living_space_ducts_attach_to_the_conditioned_zone() {
    let building = parse_ochre_sample("base-bldgtype-multifamily.xml");
    let conditioned = building
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
        .expect("conditioned zone");
    assert_eq!(conditioned.duct_systems.len(), 2, "Ducts1 and Ducts2");
    assert!(
        conditioned
            .duct_systems
            .iter()
            .all(|duct| duct.location == DuctLocation::InsideConditionedSpace),
        "living-space ducts must be inside conditioned space"
    );
    assert!(
        !building
            .parse_warnings
            .iter()
            .any(|w| w.message.starts_with("duct '")),
        "a conditioned-space duct needs no warning, got {:?}",
        building.parse_warnings
    );
}

/// `under slab` is a valid HPXML location with no modeled thermal zone: the
/// parser warns once per duct in document order and fabricates no zone.
#[test]
fn dehumidifier_under_slab_ducts_warn_in_document_order() {
    let building = parse_ochre_sample("base-appliances-dehumidifier.xml");
    assert!(
        building
            .zones
            .iter()
            .all(|zone| zone.duct_systems.is_empty()),
        "no zone may host an under-slab duct"
    );
    let warnings: Vec<&str> = building
        .parse_warnings
        .iter()
        .filter(|w| w.message.starts_with("duct '"))
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(warnings.len(), 2, "one warning per duct: {warnings:?}");
    assert!(
        warnings[0].contains("Ducts1") && warnings[0].contains("under slab"),
        "first warning: {}",
        warnings[0]
    );
    assert!(
        warnings[1].contains("Ducts2") && warnings[1].contains("under slab"),
        "second warning: {}",
        warnings[1]
    );
    assert!(
        building
            .parse_warnings
            .iter()
            .filter(|w| w.message.starts_with("duct '"))
            .all(|w| w.source.as_ref() == "hpxml"),
        "duct warnings must name the hpxml producer"
    );
}

/// A conditioned-space or nonthermal duct fixture resolves with no fabricated
/// duct zone: `duct_zone_id` is absent from both ducted HVAC equipment specs.
#[test]
fn conditioned_and_nonthermal_duct_fixtures_resolve_with_no_duct_zone() {
    for sample in [
        "base-bldgtype-multifamily.xml",
        "base-appliances-dehumidifier.xml",
    ] {
        let building = parse_ochre_sample(sample);
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap_or_else(|e| panic!("{sample} must resolve: {e:?}"));
        for equipment in ["Gas Furnace", "Air Conditioner"] {
            let spec = specs
                .iter()
                .find(|spec| spec.name == equipment)
                .unwrap_or_else(|| panic!("{sample}: {equipment} must resolve"));
            assert!(
                !spec.parameters.contains_key("duct_zone_id"),
                "{sample}: {equipment} must not carry a fabricated duct zone"
            );
        }
    }
}

/// The unconditioned-basement fixture's ducts deposit their ASHRAE 152 DSE
/// losses into the foundation zone, never the conditioned zone.
#[test]
fn unconditioned_basement_ducts_resolve_to_the_foundation_dse_zone() {
    use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
    use hares_equipment::hvac::heating_config::GasFurnaceConfig;

    // The fixture declares no site coordinates; the DSE needs them.
    let building = parse_edited_sample("base-foundation-unconditioned-basement.xml", |xml| {
        xml.replacen(
            "<SiteType>suburban</SiteType>",
            "<SiteType>suburban</SiteType><Latitude>40.0</Latitude>\
             <Longitude>-105.0</Longitude>",
            1,
        )
    });
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the unconditioned-basement fixture must resolve");

    // Zones sort conditioned, attic, foundation, so the foundation is zone 3.
    let furnace = specs
        .iter()
        .find(|spec| spec.name == "Gas Furnace")
        .expect("the fixture's gas furnace must resolve");
    let furnace_cfg: GasFurnaceConfig = furnace
        .typed_config
        .as_ref()
        .expect("the gas furnace must carry a typed config")
        .typed()
        .expect("the gas furnace typed config must deserialize");
    assert_eq!(
        furnace_cfg.ducts.duct_zone_id,
        Some(3),
        "conditioned=1, attic=2, foundation=3"
    );
    assert_eq!(
        furnace
            .parameters
            .get("duct_zone_type")
            .and_then(|v| v.as_str()),
        Some("basement_ins_ceiling")
    );
    assert!(
        furnace_cfg.ducts.dse_heat.is_none(),
        "HPXML resolves duct geometry rather than a precomputed static DSE"
    );
    assert!(
        furnace_cfg.ducts.duct_zone_type.as_deref() == Some("basement_ins_ceiling"),
        "the furnace carries the resolved basement duct zone type"
    );
    assert!(
        furnace_cfg.ducts.duct_supply_area_m2.is_some()
            && furnace_cfg.ducts.duct_return_area_m2.is_some(),
        "the furnace carries the resolved duct areas"
    );

    let ac = specs
        .iter()
        .find(|spec| spec.name == "Air Conditioner")
        .expect("the fixture's central AC must resolve");
    let ac_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("the central AC must carry a typed config")
        .typed()
        .expect("the central AC typed config must deserialize");
    assert_eq!(ac_cfg.duct.duct_zone_id, Some(3));
    assert_eq!(
        ac.parameters.get("duct_zone_type").and_then(|v| v.as_str()),
        Some("basement_ins_ceiling")
    );
    assert!(
        ac_cfg.duct.dse_cool.is_none(),
        "HPXML resolves duct geometry rather than a precomputed static DSE"
    );
    assert!(
        ac_cfg.duct.duct_zone_type.as_deref() == Some("basement_ins_ceiling"),
        "the central AC carries the resolved basement duct zone type"
    );
}

/// The unconditioned attic ducts in `base-pv-battery` declare their leakage as
/// `CFM25` (75 supply / 25 return). The real parse-to-resolve path must convert
/// each axis's CFM25 against its fan flow and match the equivalent direct
/// fraction.
#[test]
fn cfm25_unconditioned_ducts_match_the_equivalent_direct_fraction_leakage() {
    let building = parse_ochre_sample("base-pv-battery.xml");
    for (duct_type, expected_cfm25) in [(DuctType::Supply, 75.0), (DuctType::Return, 25.0)] {
        let actual = building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .find(|duct| duct.duct_type == duct_type)
            .and_then(|duct| duct.leakage_cfm25);
        assert_eq!(
            actual,
            Some(expected_cfm25),
            "the real fixture must preserve its {duct_type:?} CFM25 measurement"
        );
    }
    let cfm25_leakage = resolve_duct_leakage(&building);
    for (label, value) in [
        ("heating supply", cfm25_leakage.heating_supply),
        ("heating return", cfm25_leakage.heating_return),
        ("cooling supply", cfm25_leakage.cooling_supply),
        ("cooling return", cfm25_leakage.cooling_return),
    ] {
        let fraction = value.unwrap_or_else(|| panic!("{label}: CFM25 resolves to a fraction"));
        assert!(
            fraction.is_finite() && (0.0..1.0).contains(&fraction),
            "{label}: CFM25 must resolve to a real fraction, got {fraction}"
        );
    }

    // Heating and cooling use different fan flows (350 vs 400 CFM/ton), so the
    // equivalent direct fraction differs per axis.
    let heating_equivalent = cfm25_as_direct_fraction(
        &building,
        fan_flow_cfm(cfm25_leakage.heating_capacity_w, 350.0),
    );
    let cooling_equivalent = cfm25_as_direct_fraction(
        &building,
        fan_flow_cfm(cfm25_leakage.cooling_capacity_w, 400.0),
    );

    let heating_direct = resolve_duct_leakage(&heating_equivalent);
    let cooling_direct = resolve_duct_leakage(&cooling_equivalent);
    for (label, cfm25_value, direct_value) in [
        (
            "heating supply",
            cfm25_leakage.heating_supply,
            heating_direct.heating_supply,
        ),
        (
            "heating return",
            cfm25_leakage.heating_return,
            heating_direct.heating_return,
        ),
        (
            "cooling supply",
            cfm25_leakage.cooling_supply,
            cooling_direct.cooling_supply,
        ),
        (
            "cooling return",
            cfm25_leakage.cooling_return,
            cooling_direct.cooling_return,
        ),
    ] {
        let cfm25_value = cfm25_value.expect("CFM25 leakage resolves");
        let direct_value = direct_value.expect("direct leakage exists");
        assert!(
            (cfm25_value - direct_value).abs() < 1e-12,
            "{label}: CFM25 leakage ({cfm25_value}) must match the direct fraction ({direct_value})"
        );
    }
}

#[test]
fn explicit_slab_without_foundations_group_stays_warning_free() {
    // BEopt_example.xml declares its living-space slab explicitly and no
    // <Foundations> group: the slab-on-grade default is the document's own
    // declaration, so no foundation warning is due.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data/examples/BEopt_example.xml");
    let building = parse_hpxml(&path).expect("BEopt example parses");
    assert!(building.foundation_name.is_none());
    assert!(
        !building
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("no <Foundations> group")),
        "an explicit slab is not missing input, got {:?}",
        building.parse_warnings
    );
}

// ===========================================================================
// Per-AirDistribution multi-duct leakage apportionment
// ===========================================================================

fn duct_by_id<'a>(
    building: &'a hares_input::Building,
    id: &str,
) -> &'a hares_input::hpxml::DuctSystem {
    building
        .zones
        .iter()
        .flat_map(|zone| &zone.duct_systems)
        .find(|duct| duct.id == id)
        .unwrap_or_else(|| panic!("duct '{id}' expected"))
}

fn duct_warning_messages(building: &hares_input::Building) -> Vec<&str> {
    building
        .parse_warnings
        .iter()
        .filter(|warning| warning.message.starts_with("duct '"))
        .map(|warning| warning.message.as_str())
        .collect()
}

/// The real OS-HPXML samples apportion each `<AirDistribution>`'s per-side
/// leakage across its same-side child `<Ducts>`: an explicit-area pool splits
/// by effective area, a fraction-only pool by `FractionDuctArea`, and a
/// nonthermal sibling stays in the denominator before it is warned and
/// skipped.
#[test]
fn os_hpxml_samples_apportion_multi_duct_leakage() {
    let area = hares_physics::units::area_ft2_to_m2;

    // Explicit areas: supply 75 splits 112.5/37.5 across the attic and the
    // exterior wall; the return's single outside duct keeps the raw 25.
    let two_stories = parse_vendored_sample("base-enclosure-2stories.xml");
    assert_eq!(
        duct_by_id(&two_stories, "Ducts1").leakage_cfm25,
        Some(56.25)
    );
    assert_eq!(
        duct_by_id(&two_stories, "Ducts1").surface_area_m2,
        Some(area(112.5))
    );
    assert_eq!(duct_by_id(&two_stories, "Ducts2").leakage_cfm25, Some(25.0));
    assert_eq!(
        duct_by_id(&two_stories, "Ducts2").surface_area_m2,
        Some(area(37.5))
    );
    assert_eq!(
        duct_by_id(&two_stories, "Ducts4").leakage_cfm25,
        None,
        "the conditioned living-space sibling receives no share"
    );
    let warnings = duct_warning_messages(&two_stories);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("Ducts3") && warnings[0].contains("exterior wall"));

    // Fraction-only pool: the same shares from 0.75/0.25 fractions, with no
    // conductive area synthesized.
    let fractions = parse_vendored_sample("base-hvac-ducts-area-fractions.xml");
    assert_eq!(duct_by_id(&fractions, "Ducts1").leakage_cfm25, Some(56.25));
    assert_eq!(duct_by_id(&fractions, "Ducts1").surface_area_m2, None);
    assert_eq!(duct_by_id(&fractions, "Ducts2").leakage_cfm25, Some(25.0));
    assert_eq!(duct_by_id(&fractions, "Ducts2").surface_area_m2, None);
    let warnings = duct_warning_messages(&fractions);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("Ducts3") && warnings[0].contains("exterior wall"));

    // Multipliers scale the stored effective area: 150 * 0.5 and 50 * 1.5 are
    // both 75 ft2, and each single outside duct keeps its raw measurement.
    let multipliers = parse_vendored_sample("base-hvac-ducts-area-multipliers.xml");
    assert_eq!(duct_by_id(&multipliers, "Ducts1").leakage_cfm25, Some(75.0));
    assert!(
        (duct_by_id(&multipliers, "Ducts1").surface_area_m2.unwrap() - area(75.0)).abs() <= 1e-9,
        "150 ft2 * 0.5 must be 75 ft2"
    );
    assert_eq!(duct_by_id(&multipliers, "Ducts2").leakage_cfm25, Some(25.0));
    assert!(
        (duct_by_id(&multipliers, "Ducts2").surface_area_m2.unwrap() - area(75.0)).abs() <= 1e-9,
        "50 ft2 * 1.5 must be 75 ft2"
    );
    assert!(duct_warning_messages(&multipliers).is_empty());
}

/// Each `<AirDistribution>` in the multi-system sample apportions
/// independently: every distribution's attic supply keeps 37.5 of its 75 and
/// its attic return 12.5 of its 25, with the `outside` sibling warned and
/// skipped.
#[test]
fn os_hpxml_multiple_distributions_apportion_independently() {
    let building = parse_vendored_sample("base-hvac-multiple.xml");
    for (supply_id, return_id, outside_supply, outside_return) in [
        ("Ducts1", "Ducts3", "Ducts2", "Ducts4"),
        ("Ducts5", "Ducts7", "Ducts6", "Ducts8"),
        ("Ducts9", "Ducts11", "Ducts10", "Ducts12"),
        ("Ducts13", "Ducts15", "Ducts14", "Ducts16"),
    ] {
        assert_eq!(
            duct_by_id(&building, supply_id).leakage_cfm25,
            Some(37.5),
            "{supply_id}"
        );
        assert_eq!(
            duct_by_id(&building, return_id).leakage_cfm25,
            Some(12.5),
            "{return_id}"
        );
        assert!(
            building
                .zones
                .iter()
                .flat_map(|zone| &zone.duct_systems)
                .all(|duct| duct.id != outside_supply && duct.id != outside_return),
            "{outside_supply}/{outside_return} must be skipped"
        );
    }
    assert_eq!(
        duct_warning_messages(&building).len(),
        8,
        "one warning per outside duct"
    );
}

/// A same-zone unconditioned supply split 60/40 and an equivalent unsplit
/// duct conserve Percent and CFM25 leakage, conductive DSE inputs, and the
/// typed ASHRAE 152 heating DSE.
#[test]
fn split_same_zone_unconditioned_ducts_conserve_dse_inputs() {
    fn crawlspace_document(supply_ducts: &str, units: &str, value: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType><Latitude>40.0</Latitude>
          <Longitude>-105.0</Longitude></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Foundations><Foundation><FloorArea units="ft2">1000</FloorArea></Foundation></Foundations>
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="HVACDist1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakSupply"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>{value}</Value>
                    <Units>{units}</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                {supply_ducts}
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          <HeatingSystem>
            <SystemIdentifier id="Furnace"/>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.92</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn crawlspace_duct(id: &str, area_ft2: f64) -> String {
        format!(
            "<Ducts><SystemIdentifier id=\"{id}\"/><DuctType>supply</DuctType>\
             <DuctInsulationRValue units=\"hr-ft2-F/BTU\">6</DuctInsulationRValue>\
             <DuctSurfaceArea units=\"ft2\">{area_ft2}</DuctSurfaceArea>\
             <DuctLocation>crawlspace - vented</DuctLocation></Ducts>"
        )
    }

    fn furnace_duct_inputs(xml: &str) -> (f64, f64, f64, f64, Option<u16>) {
        let building = parse_building(xml).expect("the document must parse");
        let supply_cfm25 = building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .filter(|duct| duct.duct_type == hares_input::hpxml::DuctType::Supply)
            .filter_map(|duct| duct.leakage_cfm25)
            .sum();
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("the document must resolve");
        let furnace = specs
            .iter()
            .find(|spec| spec.name == "Gas Furnace")
            .expect("the gas furnace must resolve");
        let config: hares_equipment::hvac::heating_config::GasFurnaceConfig = furnace
            .typed_config
            .as_ref()
            .expect("the gas furnace must have a typed config")
            .typed()
            .expect("the typed config must deserialize");
        (
            config
                .ducts
                .duct_supply_leakage_frac
                .expect("the unconditioned supply duct must resolve a leakage fraction"),
            supply_cfm25,
            config
                .ducts
                .duct_supply_area_m2
                .expect("the supply duct area must resolve"),
            config
                .ducts
                .duct_supply_r_m2_k_w
                .expect("the supply nominal R must resolve"),
            config.ducts.duct_zone_id,
        )
    }

    for (units, value, expected_cfm25) in [("Percent", "0.10", 0.0), ("CFM25", "100", 100.0)] {
        let unsplit = crawlspace_document(&crawlspace_duct("SupplyDuct", 100.0), units, value);
        let split = crawlspace_document(
            &format!(
                "{}{}",
                crawlspace_duct("SupplyDuctA", 60.0),
                crawlspace_duct("SupplyDuctB", 40.0)
            ),
            units,
            value,
        );

        let (unsplit_leakage, unsplit_cfm25, unsplit_area, unsplit_r, unsplit_zone) =
            furnace_duct_inputs(&unsplit);
        let (split_leakage, split_cfm25, split_area, split_r, split_zone) =
            furnace_duct_inputs(&split);
        if units == "Percent" {
            assert!(
                (unsplit_leakage - 0.10).abs() < 1e-12,
                "{units}: the unsplit control keeps 0.10, got {unsplit_leakage}"
            );
        } else {
            assert!(
                unsplit_leakage > 0.0 && unsplit_leakage < 1.0,
                "{units}: the unsplit control converts CFM25 to a real fraction, got                  {unsplit_leakage}"
            );
        }
        assert!(
            (unsplit_cfm25 - expected_cfm25).abs() < 1e-12,
            "{units}: the unsplit control keeps {expected_cfm25} CFM25, got {unsplit_cfm25}"
        );
        assert!(
            (split_leakage - unsplit_leakage).abs() < 1e-12,
            "{units}: split leakage {split_leakage} must equal unsplit {unsplit_leakage}"
        );
        assert!(
            (split_cfm25 - unsplit_cfm25).abs() < 1e-12,
            "{units}: split CFM25 {split_cfm25} must equal unsplit {unsplit_cfm25}"
        );
        assert!(
            (split_area - unsplit_area).abs() < 1e-12,
            "{units}: split area {split_area} must equal unsplit {unsplit_area}"
        );
        assert!(
            (split_r - unsplit_r).abs() < 1e-12,
            "{units}: split R {split_r} must equal unsplit {unsplit_r}"
        );
        assert_eq!(
            split_zone, unsplit_zone,
            "{units}: split ducts must route to the same unconditioned duct zone"
        );
    }
}

#[test]
fn cfm25_duct_leakage_parse_resolve_pipeline_succeeds() {
    // HPXML with CFM25 duct leakage + an electric furnace.
    // Verifies the full parse -> resolve pipeline succeeds with CFM25 input:
    // CFM25 is stored as raw value at parse time, equipment resolution
    // completes without error, and the resolved equipment has nonzero capacity.
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <Latitude>39.7</Latitude>
          <Longitude>-105.0</Longitude>
        </Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="HVACDist1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakCFM25"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>100</Value>
                    <Units>CFM25</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct"/>
                  <DuctType>supply</DuctType>
                  <DuctSurfaceArea units="m2">20</DuctSurfaceArea>
                  <DuctInsulationRValue units="m2K/W">0.5</DuctInsulationRValue>
                  <DuctLocation>conditioned space</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          <HeatingSystem>
            <SystemIdentifier id="ElecFurnace"/>
            <HeatingSystemType>ElectricResistance</HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity units="W">12000</HeatingCapacity>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>1.0</Value>
            </AnnualHeatingEfficiency>
            <FractionDHWLoadServed>0</FractionDHWLoadServed>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    use hares_input::hpxml::building::DuctType;

    let building = parse_building(xml).expect("should parse HPXML with CFM25 duct leakage");

    // Verify CFM25 is stored in the duct system struct.
    let supply = building
        .zones
        .iter()
        .flat_map(|z| &z.duct_systems)
        .find(|d| d.duct_type == DuctType::Supply)
        .expect("supply duct expected");
    assert_eq!(
        supply.leakage_fraction, None,
        "CFM25 unit must not set leakage_fraction at parse time"
    );
    assert_eq!(
        supply.leakage_cfm25,
        Some(100.0),
        "CFM25 raw value must be stored for deferred conversion"
    );

    // Resolve equipment - exercises the full parse -> resolve pipeline.
    // CFM25 conversion to fraction happens inside compute_duct_config,
    // but DSE is skipped for ducts in conditioned space. The key
    // integration assertion is that equipment resolution does not error
    // when CFM25 duct leakage is present (the old bug caused silent
    // zeroing, not a crash, but verifying the full pipeline runs is
    // still a valid integration smoke test).
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("equipment resolution must succeed with CFM25 duct leakage");

    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    // ElectricResistance without duct distribution resolves to Electric Baseboard.
    let furnace = specs
        .iter()
        .find(|s| s.name == "Electric Baseboard")
        .unwrap_or_else(|| panic!("no Electric Baseboard in specs: {names:?}"));
    assert!(
        furnace
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            > 0.0,
        "resolved equipment must have nonzero heating capacity"
    );
}
