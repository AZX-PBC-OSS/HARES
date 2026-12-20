//! HPXML 4.x `<ConnectedDevice>` controller-metadata parsing and its
//! propagation through `EquipmentConfig.hvac_controller`.

use super::*;
use crate::hpxml::xml_helpers::parse_connected_device;
use hares_types::HvacControllerConnectivity::{Conventional, Smart, Unspecified};
use hares_types::HvacControllerWiring;
use hares_types::RemoteDrAddressability::{
    Addressable, NotAddressable, Unspecified as DrUnspecified,
};

/// A `BuildingDetails` node whose `HVACControl` carries the given inner XML.
fn details_with_control(control_inner: &str) -> XmlNode {
    let xml = format!(
        r#"<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACControl>{control_inner}</HVACControl>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>"#
    );
    let root = parse_xml_document(&xml).expect("XML must parse");
    root.path(&[&BUILDING, &BUILDING_DETAILS])
        .expect("details node must exist")
        .clone()
}

fn metadata_for_control(control_inner: &str) -> HvacControllerMetadata {
    let details = details_with_control(control_inner);
    parse_connected_device(&details).expect("the controller declaration must parse")
}

fn parse_err_for_control(control_inner: &str) -> String {
    let details = details_with_control(control_inner);
    let error =
        parse_connected_device(&details).expect_err("the controller declaration must fail closed");
    assert!(
        matches!(&error, HpxmlError::Parse(_)),
        "invalid controller metadata is a parse error, got {error:?}"
    );
    error.to_string()
}

#[test]
fn connected_device_absent_resolves_unspecified() {
    let metadata = metadata_for_control("<SystemIdentifier id='HVACControl1'/>");
    assert_eq!(
        metadata.connectivity(),
        Unspecified {
            remote_dr_addressable: DrUnspecified
        }
    );
    assert_eq!(metadata.wiring(), HvacControllerWiring::Unspecified);
}

#[test]
fn absent_hvac_control_resolves_unspecified() {
    let xml = r#"<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building><BuildingDetails><Systems /></BuildingDetails></Building>
            </HPXML>"#;
    let root = parse_xml_document(xml).expect("XML must parse");
    let details = root
        .path(&[&BUILDING, &BUILDING_DETAILS])
        .expect("details node must exist");
    assert_eq!(
        parse_connected_device(details).expect("no control parses to the default"),
        HvacControllerMetadata::default()
    );
}

#[test]
fn is_connected_false_resolves_conventional() {
    let metadata =
        metadata_for_control("<ConnectedDevice><IsConnected>false</IsConnected></ConnectedDevice>");
    assert_eq!(metadata.connectivity(), Conventional);
    assert_eq!(
        metadata.remote_dr_addressability(),
        NotAddressable,
        "a conventional thermostat is never remote DR addressable"
    );
}

#[test]
fn is_connected_false_with_dr_false_resolves_conventional() {
    let metadata = metadata_for_control(
        "<ConnectedDevice><IsConnected>0</IsConnected>\
         <DemandResponseCapability>0</DemandResponseCapability></ConnectedDevice>",
    );
    assert_eq!(metadata.connectivity(), Conventional);
}

#[test]
fn is_connected_true_with_absent_dr_resolves_smart_unspecified() {
    let metadata =
        metadata_for_control("<ConnectedDevice><IsConnected>true</IsConnected></ConnectedDevice>");
    assert_eq!(
        metadata.connectivity(),
        Smart {
            remote_dr_addressable: DrUnspecified
        }
    );
}

#[test]
fn is_connected_true_with_dr_false_resolves_smart_not_addressable() {
    let metadata = metadata_for_control(
        "<ConnectedDevice><IsConnected>true</IsConnected>\
         <DemandResponseCapability>false</DemandResponseCapability></ConnectedDevice>",
    );
    assert_eq!(
        metadata.connectivity(),
        Smart {
            remote_dr_addressable: NotAddressable
        }
    );
}

#[test]
fn is_connected_true_with_dr_true_resolves_smart_addressable() {
    let metadata = metadata_for_control(
        "<ConnectedDevice><IsConnected>1</IsConnected>\
         <DemandResponseCapability>1</DemandResponseCapability></ConnectedDevice>",
    );
    assert_eq!(
        metadata.connectivity(),
        Smart {
            remote_dr_addressable: Addressable
        }
    );
}

#[test]
fn connected_device_without_is_connected_fails_closed() {
    let err = parse_err_for_control("<ConnectedDevice />");
    assert!(
        err.contains("IsConnected"),
        "the error names the missing element: {err}"
    );
}

#[test]
fn non_boolean_is_connected_fails_closed() {
    let err = parse_err_for_control(
        "<ConnectedDevice><IsConnected>maybe</IsConnected></ConnectedDevice>",
    );
    assert!(
        err.contains("IsConnected") && err.contains("maybe"),
        "the error names the element and the text received: {err}"
    );
}

#[test]
fn non_boolean_demand_response_capability_fails_closed() {
    let err = parse_err_for_control(
        "<ConnectedDevice><IsConnected>true</IsConnected>\
         <DemandResponseCapability>enrolled</DemandResponseCapability></ConnectedDevice>",
    );
    assert!(
        err.contains("DemandResponseCapability") && err.contains("enrolled"),
        "the error names the element and the text received: {err}"
    );
}

#[test]
fn conventional_with_dr_true_fails_closed() {
    let err = parse_err_for_control(
        "<ConnectedDevice><IsConnected>false</IsConnected>\
         <DemandResponseCapability>true</DemandResponseCapability></ConnectedDevice>",
    );
    assert!(
        err.contains("conventional thermostat"),
        "the error states the contradiction: {err}"
    );
}

#[test]
fn control_type_is_ignored() {
    let legacy_only = metadata_for_control("<ControlType>smart thermostat</ControlType>");
    assert_eq!(
        legacy_only,
        HvacControllerMetadata::default(),
        "ControlType alone never infers controller connectivity"
    );

    let metadata = metadata_for_control(
        "<ControlType>programmable thermostat</ControlType>\
         <ConnectedDevice><IsConnected>true</IsConnected>\
         <DemandResponseCapability>true</DemandResponseCapability></ConnectedDevice>",
    );
    assert_eq!(
        metadata.connectivity(),
        Smart {
            remote_dr_addressable: Addressable
        },
        "a conflicting legacy ControlType does not override ConnectedDevice"
    );
    assert_eq!(metadata.wiring(), HvacControllerWiring::Unspecified);
}

#[test]
fn typed_configs_carry_the_parsed_controller_metadata() {
    let systems = r#"<HVAC>
          <HVACControl>
            <ConnectedDevice>
              <IsConnected>true</IsConnected>
              <DemandResponseCapability>true</DemandResponseCapability>
            </ConnectedDevice>
          </HVACControl>
          <HeatingSystem>
            <SystemIdentifier id="hs1"/>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
          <CoolingSystem>
            <SystemIdentifier id="cs1"/>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingSystemFuel>electricity</CoolingSystemFuel>
            <CoolingCapacity>24000</CoolingCapacity>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>13.0</Value></AnnualCoolingEfficiency>
          </CoolingSystem>
        </HVAC>"#;
    for spec in resolve_systems(systems).expect("the systems resolve") {
        let config = spec.typed_config.as_ref().expect("typed config");
        assert_eq!(
            config.hvac_controller.connectivity(),
            Smart {
                remote_dr_addressable: Addressable
            },
            "every resolved HVAC unit carries the dwelling's controller declaration"
        );
    }
}

#[test]
fn heat_pump_pair_both_axes_carry_the_parsed_controller_metadata() {
    let systems = r#"<HVAC>
          <HVACControl>
            <ConnectedDevice>
              <IsConnected>true</IsConnected>
              <DemandResponseCapability>false</DemandResponseCapability>
            </ConnectedDevice>
          </HVACControl>
          <HeatPump>
            <SystemIdentifier id="hp1"/>
            <HeatPumpType>air-to-air</HeatPumpType>
            <HeatPumpFuel>electricity</HeatPumpFuel>
            <HeatingCapacity>36000</HeatingCapacity>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
          </HeatPump>
        </HVAC>"#;
    let specs = resolve_systems(systems).expect("the heat pump resolves");
    let axes: Vec<_> = specs
        .iter()
        .map(|spec| {
            (
                spec.name.as_str(),
                spec.typed_config
                    .as_ref()
                    .expect("typed config")
                    .hvac_controller
                    .connectivity(),
            )
        })
        .collect();
    assert_eq!(
        axes,
        vec![
            (
                "ASHP Heater",
                Smart {
                    remote_dr_addressable: NotAddressable
                }
            ),
            (
                "ASHP Cooler",
                Smart {
                    remote_dr_addressable: NotAddressable
                }
            ),
        ],
        "both axes of one HeatPump element carry the dwelling's controller declaration"
    );
}

#[test]
fn resolved_specs_default_to_unspecified_without_connected_device() {
    let systems = r#"<HVAC>
          <HeatingSystem>
            <SystemIdentifier id="hs1"/>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>"#;
    let specs = resolve_systems(systems).expect("the system resolves");
    let config = specs[0].typed_config.as_ref().expect("typed config");
    assert_eq!(
        config.hvac_controller,
        HvacControllerMetadata::default(),
        "a document without the declaration resolves to the unspecified default"
    );
}

#[test]
fn baseboard_distribution_never_sets_line_voltage() {
    // Electric baseboard is the canonical line-voltage class in other
    // tools' inference rules; HARES never infers the wiring class, so
    // even a smart connected declaration leaves it unspecified.
    let systems = r#"<HVAC>
          <HVACControl>
            <ConnectedDevice><IsConnected>true</IsConnected></ConnectedDevice>
          </HVACControl>
          <HeatingSystem>
            <SystemIdentifier id="bb1"/>
            <HeatingSystemType><ElectricResistance /></HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity>12000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>COP</Units><Value>1.0</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>"#;
    let specs = resolve_systems(systems).expect("the baseboard resolves");
    let config = specs[0].typed_config.as_ref().expect("typed config");
    assert_eq!(
        config.hvac_controller.wiring(),
        HvacControllerWiring::Unspecified
    );
    assert_eq!(
        config.hvac_controller.connectivity(),
        Smart {
            remote_dr_addressable: DrUnspecified
        }
    );
}

#[test]
fn contradictory_connected_device_fails_the_resolution() {
    let systems = r#"<HVAC>
          <HVACControl>
            <ConnectedDevice>
              <IsConnected>false</IsConnected>
              <DemandResponseCapability>true</DemandResponseCapability>
            </ConnectedDevice>
          </HVACControl>
          <HeatingSystem>
            <SystemIdentifier id="hs1"/>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>"#;
    let err = resolve_systems(systems)
        .expect_err("the contradictory declaration must fail the resolution");
    assert!(
        err.to_string().contains("conventional thermostat"),
        "the resolution error states the contradiction: {err}"
    );
}

#[test]
fn rebuilt_config_from_params_retains_controller_metadata() {
    // The autosize-deferred path rebuilds a typed config from
    // spec.parameters alone, so the parameter channel must still carry
    // the controller metadata there.
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(60_000.0));
    params.insert("efficiency_afue".to_string(), json!(0.80));
    params.insert("fuel_type".to_string(), json!("natural gas"));
    params.insert(
        "hvac_controller".to_string(),
        json!(HvacControllerMetadata::new(
            Smart {
                remote_dr_addressable: Addressable
            },
            HvacControllerWiring::Unspecified,
        )),
    );
    let rebuilt = rebuild_hvac_typed_config("Gas Furnace", &params, &DuctDseParams::default())
        .expect("the furnace rebuilds");
    assert_eq!(
        rebuilt.hvac_controller.connectivity(),
        Smart {
            remote_dr_addressable: Addressable
        },
        "the rebuild re-reads the controller metadata from the parameters"
    );
}

#[test]
fn rebuilt_config_rejects_malformed_controller_metadata() {
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(60_000.0));
    params.insert("efficiency_afue".to_string(), json!(0.80));
    params.insert("fuel_type".to_string(), json!("natural gas"));
    params.insert(
        "hvac_controller".to_string(),
        json!({"connectivity": "not-a-connectivity", "wiring": "Unspecified"}),
    );

    let err = rebuild_hvac_typed_config("Gas Furnace", &params, &DuctDseParams::default())
        .expect_err("malformed controller metadata must fail the rebuild");
    assert!(
        err.to_string().contains("hvac_controller"),
        "the error names the malformed sidecar: {err}"
    );
}

#[test]
fn merge_rebuilt_typed_config_preserves_hvac_controller() {
    let previous = EquipmentConfig::from_typed(
        "Furnace #1".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig::default(),
    )
    .expect("the previous config builds")
    .with_hvac_controller(HvacControllerMetadata::new(
        Conventional,
        HvacControllerWiring::Unspecified,
    ));
    // The rebuilt config carries no controller metadata of its own: the
    // merge must supply it from the previous config like the other
    // sidecars.
    let mut rebuild_params = Map::new();
    rebuild_params.insert("heating_capacity_w".to_string(), json!(60_000.0));
    rebuild_params.insert("efficiency_afue".to_string(), json!(0.80));
    rebuild_params.insert("fuel_type".to_string(), json!("natural gas"));
    let rebuilt =
        rebuild_hvac_typed_config("Gas Furnace", &rebuild_params, &DuctDseParams::default())
            .expect("the rebuild builds");

    let merged = super::merge_rebuilt_typed_config(&previous, &rebuilt, &[], &[])
        .expect("the merge succeeds");
    assert_eq!(
        merged.hvac_controller,
        HvacControllerMetadata::new(Conventional, HvacControllerWiring::Unspecified),
        "the rebuild merge keeps the previous controller metadata"
    );
}
