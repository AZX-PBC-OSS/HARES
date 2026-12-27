//! Shared XML helper functions for HPXML parsing.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use hares_physics::units as conv;
use hares_types::{
    FuelType, HvacControllerConnectivity, HvacControllerMetadata, HvacControllerWiring,
    RemoteDrAddressability, normalize_ascii, parse_trimmed_f64,
};

use super::building::XmlNode;
use super::elements::*;

pub(crate) fn parse_fuel(raw: Option<&str>) -> Result<FuelType, super::HpxmlError> {
    let raw_str =
        raw.ok_or_else(|| super::HpxmlError::Parse("FuelType is required but was missing".into()))?;
    let normalized = normalize_ascii(raw_str);
    match normalized.as_str() {
        "electricity" | "electric" => Ok(FuelType::Electric),
        "natural gas" | "natural_gas" | "gas" => Ok(FuelType::Gas),
        "propane" => Ok(FuelType::Propane),
        "oil" | "fuel oil" | "fuel_oil" | "fuel oil 1" | "fuel oil 2" | "fuel oil 4"
        | "fuel oil 5/6" | "kerosene" | "diesel" => Ok(FuelType::Oil),
        "wood" => Ok(FuelType::Wood),
        // `woodpellet`, `wood_pellet` and `wood pellet` round-trip serde's
        // `FuelType::WoodPellet` spelling (normalized to lowercase).
        "wood pellets" | "wood_pellets" | "woodpellet" | "wood_pellet" | "wood pellet" => {
            Ok(FuelType::WoodPellet)
        }
        "coal" | "anthracite coal" | "anthracite_coal" | "bituminous coal" | "bituminous_coal"
        | "coke" => Ok(FuelType::Coal),
        "none" => Ok(FuelType::None),
        other => Err(super::HpxmlError::Parse(
            format!("unsupported FuelType '{other}'").into(),
        )),
    }
}

/// The `Parse` error a malformed autosize rebuild parameter produces: it
/// names the equipment, the exact parameter key, the received JSON value,
/// and why the value is unusable.
pub(crate) fn malformed_rebuild_param(
    equipment: &str,
    key: &str,
    value: &Value,
    detail: impl std::fmt::Display,
) -> super::HpxmlError {
    super::HpxmlError::Parse(
        format!("equipment '{equipment}' parameter '{key}' has malformed value {value}: {detail}")
            .into(),
    )
}

/// The equipment's fuel from its rebuild parameters.
///
/// An absent or JSON-null parameter is the `Gas` default. A present value
/// must be a string naming a supported fuel; a non-string or an unrecognized
/// fuel is a parse error naming the equipment, key, received value, and the
/// underlying fuel-parser failure.
pub(crate) fn param_fuel(
    name: &str,
    params: &Map<String, Value>,
) -> Result<FuelType, super::HpxmlError> {
    let Some(value) = params.get("fuel_type") else {
        return Ok(FuelType::Gas);
    };
    if value.is_null() {
        return Ok(FuelType::Gas);
    }
    let raw = value.as_str().ok_or_else(|| {
        malformed_rebuild_param(name, "fuel_type", value, "expected a string fuel name")
    })?;
    parse_fuel(Some(raw)).map_err(|err| malformed_rebuild_param(name, "fuel_type", value, err))
}

/// Validate a rebuild's original zone parameter before the typed builders'
/// `u16` conversions can truncate it or read a wrong type as absent.
pub(crate) fn validate_rebuild_zone_id(
    name: &str,
    params: &Map<String, Value>,
) -> Result<(), super::HpxmlError> {
    let config = hares_equipment::EquipmentConfig::with_payload(
        name.to_string(),
        name.to_string(),
        hares_equipment::ConfigPayload::Typed {
            type_name: name.to_string(),
            version: 1,
            data: Value::Object(params.clone()),
        },
    );
    hares_equipment::parse_zone_id_key(&config, hares_equipment::config::KEY_ZONE_ID)
        .map(|_| ())
        .map_err(|err| super::HpxmlError::Parse(err.to_string().into()))
}

pub(crate) fn element_id(node: &XmlNode) -> Option<String> {
    node.child(&SYSTEM_IDENTIFIER)
        .and_then(|id_node| id_node.attrs.get("id"))
        .cloned()
}

/// Resolve a LocalReference child element's `@idref` attribute against a lookup table.
///
/// HPXML LocalReference elements (e.g. `<AttachedToPool idref="Pool1"/>`,
/// `<RelatedHVACSystem idref="boiler1"/>`) reference another element by its
/// `SystemIdentifier/@id`. This helper extracts the `idref` from `node`'s child
/// named `child_name` and looks it up in `lookup`.
///
/// Returns `None` if the child is absent, has no `idref` attribute, or the
/// `idref` is not present in the lookup.
pub(crate) fn resolve_local_ref<'a, T>(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    lookup: &'a HashMap<String, T>,
) -> Option<&'a T> {
    let idref = node
        .child(element)
        .and_then(|a| a.attrs.get("idref"))?
        .as_str();
    lookup.get(idref)
}

pub(crate) fn child_text(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
) -> Option<String> {
    node.child(element).map(|n| n.text.trim().to_string())
}

/// The named type of `element` under `node`: its trimmed text, or the name of
/// its first named child when the element is self-closing (the HPXML
/// type-choice form, for example `<HeatingSystemType><Furnace/></...>`).
pub(crate) fn parse_named_type(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
) -> Option<String> {
    let ty = node.child(element)?;
    if !ty.text.trim().is_empty() {
        return Some(ty.text.trim().to_string());
    }
    ty.children
        .iter()
        .find(|child| !child.name.is_empty())
        .map(|child| child.name.clone())
}

/// Reads an `xs:boolean` element, whose lexical forms are `true`, `false`,
/// `1` and `0` (XML Schema Part 2, 3.2.2). Any other text is an error.
pub(crate) fn xs_boolean(
    node: &XmlNode,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<bool, super::HpxmlError> {
    match node.text.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(super::HpxmlError::InvalidField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            value_received: other.to_string(),
            reason: "an xs:boolean is one of true, false, 1 or 0".into(),
        }),
    }
}

/// [`xs_boolean`] for the child `element`, `None` when it is absent.
pub(crate) fn child_bool(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    path: &'static str,
    system_kind: &'static str,
) -> Result<Option<bool>, super::HpxmlError> {
    node.child(element)
        .map(|child| {
            let id = element_id(node).unwrap_or_else(|| "unknown".to_string());
            xs_boolean(child, path, system_kind, &id)
        })
        .transpose()
}

/// Validate a present `*UsageMultiplier` element.
///
/// The trimmed text must parse as a finite number not below 0; a malformed,
/// non-finite (`NaN`/`Inf`/`-Inf`) or negative value is an `InvalidField`
/// naming `path`, so a corrupt multiplier never silently falls back to 1.0.
/// Callers resolve absence to their own default (typically 1.0) before
/// calling.
pub(crate) fn parse_usage_multiplier(
    node: &XmlNode,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<f64, super::HpxmlError> {
    let raw = node.text.trim();
    parse_trimmed_f64(raw)
        .filter(|value| *value >= 0.0)
        .ok_or_else(|| super::HpxmlError::InvalidField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            value_received: raw.to_string(),
            reason: "must be a finite number not below 0".into(),
        })
}

/// The `Parse` error a present child numeric element with unusable text
/// produces: it names the parent element, the child element, the enclosing
/// system id (falling back to `element_id(parent)` and then `"unknown"`), and
/// the raw text received.
pub(crate) fn malformed_child_numeric_in_system(
    parent: &XmlNode,
    child: &XmlNode,
    system_id: Option<&str>,
) -> super::HpxmlError {
    let resolved = system_id
        .map(str::to_string)
        .or_else(|| element_id(parent))
        .unwrap_or_else(|| "unknown".to_string());
    super::HpxmlError::Parse(
        format!(
            "{} element '{}' on system '{}' has malformed, empty, or non-finite numeric \
             text '{}'",
            parent.name,
            child.name,
            resolved,
            child.text.trim()
        )
        .into(),
    )
}

/// The `Parse` error a present child numeric element with unusable text
/// produces when the immediate parent carries the `<SystemIdentifier>`.
pub(crate) fn malformed_child_numeric(parent: &XmlNode, child: &XmlNode) -> super::HpxmlError {
    malformed_child_numeric_in_system(parent, child, None)
}

/// The child `element`'s finite `f64`, `Ok(None)` only when it is absent,
/// carrying an explicit enclosing `system_id` for nested wrapper nodes such
/// as `<Load>`, `<extension>`, or `<Jacket>` that do not own a
/// `<SystemIdentifier>`.
///
/// A present but empty, malformed, or non-finite value is an error naming
/// the parent element, child element, system id, and raw text, so a corrupt
/// numeric leaf never reads as absent.
pub(crate) fn child_f64_in_system(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    system_id: Option<&str>,
) -> Result<Option<f64>, super::HpxmlError> {
    let Some(child) = node.child(element) else {
        return Ok(None);
    };
    parse_trimmed_f64(&child.text)
        .map(Some)
        .ok_or_else(|| malformed_child_numeric_in_system(node, child, system_id))
}

/// The child `element`'s finite `f64`, `Ok(None)` only when it is absent.
///
/// A present but empty, malformed, or non-finite value is an error naming
/// the parent element, child element, system id, and raw text, so a corrupt
/// numeric leaf never reads as absent.
pub(crate) fn child_f64(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
) -> Result<Option<f64>, super::HpxmlError> {
    child_f64_in_system(node, element, None)
}

pub(crate) fn child_temperature_c(node: &XmlNode) -> Result<Option<f64>, super::HpxmlError> {
    let Some(temp) = node
        .child(&HOT_WATER_TEMPERATURE)
        .or_else(|| node.child(&TEMPERATURE))
    else {
        return Ok(None);
    };
    let value = parse_trimmed_f64(&temp.text).ok_or_else(|| malformed_child_numeric(node, temp))?;
    let units = temp
        .attrs
        .get("units")
        .map(String::as_str)
        .unwrap_or("F")
        .to_ascii_lowercase();
    if units == "f" || units == "degf" || units == "fahrenheit" {
        Ok(Some(conv::temperature_f_to_c(value)))
    } else if units == "c" || units == "degc" || units == "celsius" {
        Ok(Some(value))
    } else {
        tracing::warn!(
            unit = %units,
            value,
            "unrecognized temperature unit in child_temperature_c; HPXML spec units \
             are F, C, degF, degC, Fahrenheit, Celsius; ignoring value"
        );
        Ok(None)
    }
}

/// A present energy element whose value cannot be used: the raw value
/// received and why it is unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnergyFieldError {
    pub value_received: String,
    pub reason: &'static str,
}

/// The joule conversion for a supported energy unit, or `None` when
/// `units` names no energy carrier the reader converts.
fn energy_converter(units: &str) -> Option<fn(f64) -> f64> {
    // One uom conversion per arm, at the read: the converter returns J.
    match units {
        "kwh" | "kwh/year" | "kwh/yr" => Some(|value| {
            uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(value)
                .get::<uom::si::energy::joule>()
        }),
        "wh" | "wh/year" | "wh/yr" => Some(|value| {
            uom::si::f64::Energy::new::<uom::si::energy::watt_hour>(value)
                .get::<uom::si::energy::joule>()
        }),
        "therm" | "therm/year" | "therm/yr" => Some(|value| {
            uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(value)
                .get::<uom::si::energy::joule>()
        }),
        _ => None,
    }
}

/// Read a child energy element (a `<Value>`/`<Units>` pair) as joules.
///
/// Published HPXML declares some energy elements (notably
/// `NominalCapacity`) with `maxOccurs="unbounded"` and units in `{kWh,
/// Ah}`. Among matching children, the first carrying a supported energy
/// unit (`kWh`, `Wh` or `therm`, including their `/year` and `/yr` forms)
/// is read, so an `Ah` declaration listed first cannot shadow a sibling
/// `kWh` one.
///
/// `Ok(None)` means no matching child exists; `Ok(Some(j))` is the
/// selected declaration's energy in joules. `Err` means a matching child
/// is present but unusable: a missing or malformed `<Value>`, a missing or
/// unrecognised `<Units>` on the only children present, or a non-finite or
/// non-positive value. Callers map absence to their `MissingField` and the
/// error to their `InvalidField`, so a present but broken declaration is
/// never misreported as absent.
pub(crate) fn child_energy_j(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
) -> std::result::Result<Option<f64>, EnergyFieldError> {
    let mut children = node.children_named(element);
    let Some(first) = children.next() else {
        return Ok(None);
    };
    // The first child's value and units drive the fail-closed diagnostic
    // when no child carries a supported energy unit.
    let first_value_received = first
        .child(&VALUE)
        .map(|n| n.text.trim().to_string())
        .unwrap_or_default();
    let first_units = child_text(first, &UNITS).map(|u| u.to_ascii_lowercase());

    for target in std::iter::once(first).chain(children) {
        let value_node = target.child(&VALUE);
        let raw_value = value_node
            .map(|n| n.text.trim().to_string())
            .unwrap_or_default();
        let Some(units) = child_text(target, &UNITS) else {
            continue;
        };
        let units = units.to_ascii_lowercase();
        // A child whose unit names no energy carrier is not the energy
        // declaration (for example a sibling `Ah` capacity); keep looking.
        let Some(convert) = energy_converter(&units) else {
            continue;
        };
        // This child declares a supported energy unit: its value must be
        // usable, never silently skipped for a sibling.
        let Some(value) = value_node.and_then(|n| parse_trimmed_f64(&n.text)) else {
            return Err(EnergyFieldError {
                value_received: raw_value,
                reason: "energy value must be a finite number",
            });
        };
        let joules = convert(value);
        if !(joules.is_finite() && joules > 0.0) {
            return Err(EnergyFieldError {
                value_received: raw_value,
                reason: "energy value must be finite and greater than 0",
            });
        }
        return Ok(Some(joules));
    }

    // Matching children exist but none declares a supported energy unit.
    let Some(units) = first_units else {
        return Err(EnergyFieldError {
            value_received: first_value_received,
            reason: "energy value requires a <Units> child (kWh, Wh or therm)",
        });
    };
    tracing::warn!(
        units = %units,
        value = %first_value_received,
        field = element.name,
        "Unrecognized energy unit; cannot convert child energy to J"
    );
    Err(EnergyFieldError {
        value_received: first_value_received,
        reason: "energy units must be one of kWh, Wh or therm",
    })
}

/// The energy carrier an annual `<Load>`'s `Units` declares: which parser
/// converts the value, and therefore which raw key (`annual_electric_j` or
/// `annual_gas_j`) its joules belong in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnnualEnergyCarrier {
    /// `kWh/year`, `W`, or an absent `Units` (the electric parser's default).
    Electric,
    /// `therm/year` or `Btuh`.
    Fuel,
}

impl AnnualEnergyCarrier {
    /// The `FuelType` the carrier's energy is modeled as: the electric
    /// parser's load is electric, the fuel parser's load is gas.
    pub(crate) fn fuel_type(self) -> FuelType {
        match self {
            Self::Electric => FuelType::Electric,
            Self::Fuel => FuelType::Gas,
        }
    }

    /// The raw annual-energy parameter key the carrier's joules belong in.
    pub(crate) fn raw_key(self) -> &'static str {
        match self {
            Self::Electric => "annual_electric_j",
            Self::Fuel => "annual_gas_j",
        }
    }
}

/// Classify an annual `<Load>`'s `Units` (already lowercased) into the
/// carrier whose parser converts it. `None` names no supported carrier.
/// [`read_annual_load`] supplies the parser's default before this call when
/// the `Units` element is absent.
fn annual_energy_carrier(units: &str) -> Option<AnnualEnergyCarrier> {
    match units {
        "kwh/year" | "kwh/yr" | "kwh" | "w" => Some(AnnualEnergyCarrier::Electric),
        "therm/year" | "therm/yr" | "therm" | "btuh" => Some(AnnualEnergyCarrier::Fuel),
        _ => None,
    }
}

/// Read an annual `<Load>`'s value and declared `Units` (lowercased),
/// defaulting an absent `Units` to `default_units`.
fn read_annual_load(
    node: &XmlNode,
    default_units: &str,
) -> Result<Option<(f64, String)>, super::HpxmlError> {
    let Some(load) = node.child(&LOAD) else {
        return Ok(None);
    };
    let system_id = element_id(node);
    let Some(value) = child_f64_in_system(load, &VALUE, system_id.as_deref())? else {
        return Ok(None);
    };
    let units = child_text(load, &UNITS)
        .unwrap_or_else(|| default_units.to_string())
        .to_ascii_lowercase();
    Ok(Some((value, units)))
}

/// Convert an annual value in one of the electric carrier's units
/// (`kWh/year`, `W`) to joules per year. One uom conversion at the read.
fn electric_annual_j(value: f64, units: &str) -> f64 {
    if units == "w" {
        conv::power_watt_to_j_per_year(value)
    } else {
        uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(value)
            .get::<uom::si::energy::joule>()
    }
}

/// Convert an annual value in one of the fuel carrier's units
/// (`therm/year`, `Btuh`) to joules per year. One uom conversion at the
/// read (the HARES therm is the unit `si_units` defines).
fn fuel_annual_j(value: f64, units: &str) -> f64 {
    if units == "btuh" {
        conv::power_btuh_to_j_per_year(value)
    } else {
        uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(value)
            .get::<uom::si::energy::joule>()
    }
}

/// Read an annual `<Load>`'s electric energy in joules per year
/// (`kWh/year` or `W`; an absent `Units` is `kWh/year`).
///
/// A unit this parser does not own, including the fuel parser's, warns and
/// yields `None`. Dual-energy callers (an appliance or heater whose `Load`
/// may declare either carrier) use [`child_annual_energy_with_carrier`]
/// instead, so a valid fuel load does not warn here before its fuel parse
/// succeeds.
pub(crate) fn child_annual_energy_j(node: &XmlNode) -> Result<Option<f64>, super::HpxmlError> {
    let Some((value, units)) = read_annual_load(node, "kwh/year")? else {
        return Ok(None);
    };
    match annual_energy_carrier(&units) {
        Some(AnnualEnergyCarrier::Electric) => Ok(Some(electric_annual_j(value, &units))),
        // A recognized fuel unit belongs to the fuel parser, and an unknown
        // unit is unrecognized; a single-carrier caller needs to hear both.
        Some(AnnualEnergyCarrier::Fuel) | None => {
            tracing::warn!(
                units,
                value,
                "Unrecognized load energy unit from PlugLoadUnits/PoolHeaterUnits; \
                 cannot convert to joules per year. Accepted: kWh/year, W."
            );
            Ok(None)
        }
    }
}

/// Read an annual `<Load>`'s fuel energy in joules per year (`therm/year`
/// or `Btuh`; an absent `Units` is `therm/year`).
///
/// A unit this parser does not own, including the electric parser's, warns
/// and yields `None`. Dual-energy callers use
/// [`child_annual_energy_with_carrier`] instead.
pub(crate) fn child_annual_fuel_energy_j(node: &XmlNode) -> Result<Option<f64>, super::HpxmlError> {
    let Some((value, units)) = read_annual_load(node, "therm/year")? else {
        return Ok(None);
    };
    match annual_energy_carrier(&units) {
        Some(AnnualEnergyCarrier::Fuel) => Ok(Some(fuel_annual_j(value, &units))),
        // A recognized electric unit belongs to the electric parser, and an
        // unknown unit is unrecognized; a single-carrier caller needs to
        // hear both.
        Some(AnnualEnergyCarrier::Electric) | None => {
            tracing::warn!(
                units,
                value,
                "Unrecognized load energy unit from PoolHeaterUnits; \
                 cannot convert to joules per year. Accepted: therm/year, Btuh."
            );
            Ok(None)
        }
    }
}

/// Read an annual `<Load>`'s energy in joules per year together with the
/// carrier its declared `Units` names.
///
/// The declared unit routes the value to the one parser that accepts it, so
/// a dual-energy caller never probes the wrong parser and logs a spurious
/// unrecognized-unit warning before the matching parse succeeds. An absent
/// `Units` is electric. A unit that names no supported carrier warns once
/// and yields `None`.
pub(crate) fn child_annual_energy_with_carrier(
    node: &XmlNode,
) -> Result<Option<(AnnualEnergyCarrier, f64)>, super::HpxmlError> {
    let Some((value, units)) = read_annual_load(node, "kwh/year")? else {
        return Ok(None);
    };
    match annual_energy_carrier(&units) {
        Some(AnnualEnergyCarrier::Electric) => Ok(Some((
            AnnualEnergyCarrier::Electric,
            electric_annual_j(value, &units),
        ))),
        Some(AnnualEnergyCarrier::Fuel) => Ok(Some((
            AnnualEnergyCarrier::Fuel,
            fuel_annual_j(value, &units),
        ))),
        None => {
            tracing::warn!(
                units,
                value,
                "Unrecognized annual load energy unit; cannot convert to joules per year. \
                 Accepted: kWh/year, W, therm/year, Btuh."
            );
            Ok(None)
        }
    }
}

pub(crate) fn descendants_named<'a>(
    node: &'a XmlNode,
    element: &'static super::elements::HpxmlElement,
) -> Vec<&'a XmlNode> {
    #[cfg(test)]
    super::elements::read_recorder::record(element.name);
    let mut out = Vec::new();
    collect_descendants(node, element, &mut out);
    out
}

fn collect_descendants<'a>(
    node: &'a XmlNode,
    element: &'static super::elements::HpxmlElement,
    out: &mut Vec<&'a XmlNode>,
) {
    if node.name == element.name {
        out.push(node);
    }
    for child in &node.children {
        collect_descendants(child, element, out);
    }
}

/// Locate the `HVACControl` node from a `BuildingDetails` subtree.
///
/// Search order: under `HVACPlant`, then `HVAC`, then any descendant.
pub(crate) fn find_hvac_control(details: &XmlNode) -> Option<&XmlNode> {
    // ResStock-style: Systems > HVAC > HVACControl
    details
        .path(&[&SYSTEMS, &HVAC, &HVAC_CONTROL])
        .or_else(|| {
            // NRELCAMP-style: HVACPlant > HVACControl
            descendants_named(details, &HVAC_PLANT)
                .into_iter()
                .find_map(|p| p.child(&HVAC_CONTROL))
        })
        .or_else(|| {
            // Any HVAC > HVACControl pairing
            descendants_named(details, &HVAC)
                .into_iter()
                .find_map(|p| p.child(&HVAC_CONTROL))
        })
        .or_else(|| details.first_descendant(&HVAC_CONTROL))
}

/// Every `HVACControl` node in document order.
pub(crate) fn all_hvac_controls(details: &XmlNode) -> Vec<&XmlNode> {
    descendants_named(details, &HVAC_CONTROL)
}

/// Parse the `<ConnectedDevice>` declaration an `HVACControl` node carries
/// into controller metadata, fail-closed.
///
/// HPXML 4.0-4.2 grounds the mapping (`HVACControlType` -> `ConnectedDevice`
/// -> required `IsConnected`, optional `DemandResponseCapability`): a missing
/// `<ConnectedDevice>` resolves to fully unspecified metadata;
/// `IsConnected=false` (with an absent or false `<DemandResponseCapability>`)
/// is a conventional thermostat; and `IsConnected=true` is a smart thermostat
/// whose remote demand-response addressability is `true`, `false`, or
/// unspecified. A `<ConnectedDevice>` without `<IsConnected>`, a non-boolean
/// lexical form, or the contradictory `IsConnected=false` with
/// `DemandResponseCapability=true` is a parse error naming the element and
/// the text received: the declaration's meaning is never guessed.
/// `<ControlType>` is not read and the wiring class is never inferred from
/// the equipment or its distribution system, so it stays unspecified.
pub(crate) fn parse_connected_device(
    details: &XmlNode,
) -> Result<HvacControllerMetadata, super::HpxmlError> {
    let Some(control) = find_hvac_control(details) else {
        return Ok(HvacControllerMetadata::default());
    };
    parse_connected_device_from_control(control)
}

/// [`parse_connected_device`] for one explicit `HVACControl` node.
pub(crate) fn parse_connected_device_from_control(
    control: &XmlNode,
) -> Result<HvacControllerMetadata, super::HpxmlError> {
    const CONNECTED_DEVICE_PATH: &str = "Systems/HVAC/HVACControl/ConnectedDevice";
    let Some(device) = control.child(&CONNECTED_DEVICE) else {
        return Ok(HvacControllerMetadata::default());
    };
    let read_boolean =
        |element: &'static super::elements::HpxmlElement| -> Result<Option<bool>, super::HpxmlError> {
            let Some(node) = device.child(element) else {
                return Ok(None);
            };
            match node.text.trim() {
                "true" | "1" => Ok(Some(true)),
                "false" | "0" => Ok(Some(false)),
                other => Err(super::HpxmlError::Parse(
                    format!(
                        "{CONNECTED_DEVICE_PATH}/{} has non-boolean text '{}'; \
                         an xs:boolean is one of true, false, 1 or 0",
                        element.name, other
                    )
                    .into(),
                )),
            }
        };
    let Some(is_connected) = read_boolean(&IS_CONNECTED)? else {
        return Err(super::HpxmlError::Parse(
            format!(
                "{CONNECTED_DEVICE_PATH} declares no <IsConnected>; a connected-device \
                 declaration must state whether its thermostat is connected"
            )
            .into(),
        ));
    };
    let demand_response = read_boolean(&DEMAND_RESPONSE_CAPABILITY)?;
    match (is_connected, demand_response) {
        (false, Some(true)) => Err(super::HpxmlError::Parse(
            format!(
                "{CONNECTED_DEVICE_PATH} declares IsConnected=false with \
                 DemandResponseCapability=true; a conventional thermostat cannot be \
                 enrolled in remote demand response"
            )
            .into(),
        )),
        (false, _) => Ok(HvacControllerMetadata::new(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        )),
        (true, demand_response) => Ok(HvacControllerMetadata::new(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: match demand_response {
                    Some(true) => RemoteDrAddressability::Addressable,
                    Some(false) => RemoteDrAddressability::NotAddressable,
                    None => RemoteDrAddressability::Unspecified,
                },
            },
            HvacControllerWiring::Unspecified,
        )),
    }
}

/// Parse a single HVAC setpoint schedule (24h array in °C) from an `HVACControl` node.
///
/// Returns `None` if no setpoint data is found for the given `hvac_type`/`weekday` combination.
/// A constant setpoint carries its daily setback (heating) or setup (cooling)
/// as OS-HPXML applies it (hvac.rb:1785-1798, `get_hvac_setpoints`): the
/// setback temperature for `TotalSetback{Hours}perWeek / 7` hours a day from
/// the start hour, which defaults to 23:00 for heating and 09:00 for cooling
/// (defaults.rb:2851-2859); weekends follow weekdays.
/// Used by both `building.rs::parse_hvac_setpoints` and `resolve_hvac.rs::parse_hvac_setpoint_params`.
pub(crate) fn parse_setpoint_from_control(
    control: &XmlNode,
    hvac_type: &str,
    weekday: bool,
) -> Result<Option<Vec<f64>>, super::HpxmlError> {
    // The declared elements the profile reads, chosen by the side and day
    // kind: the 24-hour extension arrays, the constant element, and the
    // setback or setup elements the constant carries.
    let (ext_profile, constant, setback, hours, start_hour_element, default_start_hour) =
        match (hvac_type, weekday) {
            ("Heating", true) => (
                &WEEKDAY_SETPOINT_TEMPS_HEATING_SEASON,
                &SETPOINT_TEMP_HEATING_SEASON,
                &SETBACK_TEMP_HEATING_SEASON,
                &TOTAL_SETBACK_HOURSPER_WEEK_HEATING,
                &SETBACK_START_HOUR_HEATING,
                23,
            ),
            ("Heating", false) => (
                &WEEKEND_SETPOINT_TEMPS_HEATING_SEASON,
                &SETPOINT_TEMP_HEATING_SEASON,
                &SETBACK_TEMP_HEATING_SEASON,
                &TOTAL_SETBACK_HOURSPER_WEEK_HEATING,
                &SETBACK_START_HOUR_HEATING,
                23,
            ),
            ("Cooling", true) => (
                &WEEKDAY_SETPOINT_TEMPS_COOLING_SEASON,
                &SETPOINT_TEMP_COOLING_SEASON,
                &SETUP_TEMP_COOLING_SEASON,
                &TOTAL_SETUP_HOURSPER_WEEK_COOLING,
                &SETUP_START_HOUR_COOLING,
                9,
            ),
            ("Cooling", false) => (
                &WEEKEND_SETPOINT_TEMPS_COOLING_SEASON,
                &SETPOINT_TEMP_COOLING_SEASON,
                &SETUP_TEMP_COOLING_SEASON,
                &TOTAL_SETUP_HOURSPER_WEEK_COOLING,
                &SETUP_START_HOUR_COOLING,
                9,
            ),
            _ => unreachable!("only Heating and Cooling setpoint sides exist"),
        };

    if let Some(ext) = control.child(&EXTENSION)
        && let Some(node) = ext.child(ext_profile)
    {
        let vals: Vec<f64> = node
            .text
            .trim()
            .split(',')
            .filter_map(parse_trimmed_f64)
            .map(conv::temperature_f_to_c)
            .collect();
        if vals.len() == 24 {
            return Ok(Some(vals));
        }
    }

    // Fallback: single constant value from <SetpointTemp{hvac_type}Season>
    let Some(setpoint_f) = child_f64(control, constant)? else {
        return Ok(None);
    };
    let mut setpoints = vec![conv::temperature_f_to_c(setpoint_f); 24];
    let _ = (setback, hours);
    if let Some(setback_f) = child_f64(control, setback)? {
        let hours_per_week = child_f64(control, hours)?.ok_or_else(|| {
            super::HpxmlError::Parse(
                format!("HVACControl has {} but no {}", setback.name, hours.name).into(),
            )
        })?;
        let control_id = element_id(control);
        let start_hour = control
            .child(&EXTENSION)
            .map(|ext| child_f64_in_system(ext, start_hour_element, control_id.as_deref()))
            .transpose()?
            .flatten()
            .map_or(default_start_hour, |hour| hour as usize);
        let setback_c = conv::temperature_f_to_c(setback_f);
        // Ruby's Integer() truncates the daily hours.
        let daily_hours = (hours_per_week / 7.0).trunc() as usize;
        for hour in start_hour..start_hour + daily_hours {
            setpoints[hour % 24] = setback_c;
        }
    }
    Ok(Some(setpoints))
}

/// The `InvalidField` path for the `*UsageMultiplier` element a schedule
/// extension prefix selects. The prefix is the location's capitalized name
/// (`""` for the unprefixed appliance form).
fn usage_multiplier_path(prefix: &str) -> &'static str {
    match prefix {
        "Interior" => "extension/InteriorUsageMultiplier",
        "Exterior" => "extension/ExteriorUsageMultiplier",
        "Garage" => "extension/GarageUsageMultiplier",
        _ => "extension/UsageMultiplier",
    }
}

/// The `InvalidField` path for the `*MonthlyScheduleMultipliers` element a
/// schedule extension prefix selects.
fn month_multipliers_path(prefix: &str) -> &'static str {
    match prefix {
        "Interior" => "extension/InteriorMonthlyScheduleMultipliers",
        "Exterior" => "extension/ExteriorMonthlyScheduleMultipliers",
        "Garage" => "extension/GarageMonthlyScheduleMultipliers",
        "CeilingFan" => "Lighting/extension/CeilingFanMonthlyScheduleMultipliers",
        _ => "extension/MonthlyScheduleMultipliers",
    }
}

/// Parse a `*MonthlyScheduleMultipliers` element into twelve finite
/// non-negative monthly multipliers.
///
/// An empty element returns `Ok(None)`. A twelve-element list where any value
/// is malformed, non-finite, or negative fails closed with an `InvalidField`
/// naming `path`, `system_kind`, and `system_id`. A non-empty list with a
/// count other than 12 logs a warning and returns `Ok(None)`.
pub(crate) fn parse_month_multipliers(
    node: &XmlNode,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<Option<[f64; 12]>, super::HpxmlError> {
    let raw = node.text.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let tokens: Vec<&str> = raw.split(',').collect();
    if tokens.len() == 12 {
        let mut months = [0.0_f64; 12];
        for (slot, token) in months.iter_mut().zip(tokens) {
            let Some(value) = parse_trimmed_f64(token).filter(|v| *v >= 0.0) else {
                return Err(super::HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id: system_id.to_string(),
                    value_received: raw.to_string(),
                    reason: "monthly schedule multipliers must be 12 finite non-negative numbers"
                        .into(),
                });
            };
            *slot = value;
        }
        return Ok(Some(months));
    }
    let parsed_count = tokens
        .iter()
        .filter_map(|token| parse_trimmed_f64(token))
        .count();
    if parsed_count > 0 {
        tracing::warn!(
            key = %node.name,
            count = parsed_count,
            "MonthlyScheduleMultipliers has unexpected number of values (expected 12); ignoring"
        );
    }
    Ok(None)
}

/// Parse schedule extension parameters from an `<extension>` child.
///
/// Extracts `WeekdayScheduleFractions`, `WeekendScheduleFractions`,
/// `MonthlyScheduleMultipliers`, `UsageMultiplier`, `FracSensible`,
/// `FracLatent`, and `FracRadiant` from `<extension>` children.
/// The `prefix` parameter disambiguates keys when a node has multiple
/// extension sections (e.g. `"LightingWeekdayScheduleFractions"`).
/// `system_kind` labels the enclosing system in the `InvalidField` a
/// malformed `UsageMultiplier` produces.
pub(crate) fn parse_schedule_extension_params(
    node: &XmlNode,
    prefix: &str,
    system_kind: &'static str,
) -> Result<Vec<(String, Value)>, super::HpxmlError> {
    // The prefixed extension element's node: the prefix (a location's
    // capitalized name, e.g. "Interior") is prepended to the declared
    // element's name, so the lookup is by the computed name of a declared
    // element, never a positional literal.
    fn ext_child<'a>(
        ext: &'a XmlNode,
        prefix: &str,
        element: &'static super::elements::HpxmlElement,
    ) -> Option<&'a XmlNode> {
        let name = if prefix.is_empty() {
            element.name.to_string()
        } else {
            format!("{prefix}{}", element.name)
        };
        ext.children.iter().find(|n| n.name == name)
    }

    let mut out = Vec::new();
    let Some(ext) = node.child(&EXTENSION) else {
        return Ok(out);
    };

    if let Some(frac_node) = ext_child(ext, prefix, &WEEKDAY_SCHEDULE_FRACTIONS) {
        let key = format!("{prefix}{}", WEEKDAY_SCHEDULE_FRACTIONS.name);
        let vals: Vec<f64> = frac_node
            .text
            .trim()
            .split(',')
            .filter_map(parse_trimmed_f64)
            .collect();
        if vals.len() == 24 {
            out.push(("weekday_schedule_fractions".to_string(), json!(vals)));
        } else if !vals.is_empty() {
            tracing::warn!(
                key = %key,
                count = vals.len(),
                "WeekdayScheduleFractions has unexpected number of values (expected 24); ignoring"
            );
        }
    }
    if let Some(frac_node) = ext_child(ext, prefix, &WEEKEND_SCHEDULE_FRACTIONS) {
        let key = format!("{prefix}{}", WEEKEND_SCHEDULE_FRACTIONS.name);
        let vals: Vec<f64> = frac_node
            .text
            .trim()
            .split(',')
            .filter_map(parse_trimmed_f64)
            .collect();
        if vals.len() == 24 {
            out.push(("weekend_schedule_fractions".to_string(), json!(vals)));
        } else if !vals.is_empty() {
            tracing::warn!(
                key = %key,
                count = vals.len(),
                "WeekendScheduleFractions has unexpected number of values (expected 24); ignoring"
            );
        }
    }
    if let Some(mult_node) = ext_child(ext, prefix, &USAGE_MULTIPLIER) {
        let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
        let mult = parse_usage_multiplier(
            mult_node,
            usage_multiplier_path(prefix),
            system_kind,
            &system_id,
        )?;
        out.push(("usage_multiplier".to_string(), json!(mult)));
    }

    if let Some(mult_node) = ext_child(ext, prefix, &MONTHLY_SCHEDULE_MULTIPLIERS) {
        let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
        if let Some(vals) = parse_month_multipliers(
            mult_node,
            month_multipliers_path(prefix),
            system_kind,
            &system_id,
        )? {
            out.push(("month_multipliers".to_string(), json!(vals)));
        }
    }

    let enclosing_id = element_id(node);
    if let Some(frac) = child_f64_in_system(ext, &FRAC_SENSIBLE, enclosing_id.as_deref())? {
        out.push(("sensible_gain_fraction".to_string(), json!(frac)));
    }
    if let Some(frac) = child_f64_in_system(ext, &FRAC_LATENT, enclosing_id.as_deref())? {
        out.push(("latent_gain_fraction".to_string(), json!(frac)));
    }
    if let Some(frac) = child_f64_in_system(ext, &FRAC_RADIANT, enclosing_id.as_deref())? {
        out.push(("radiative_gain_fraction".to_string(), json!(frac)));
    }

    // Passthrough keys for event-based load equipment configuration.
    // EventBasedLoad::init() reads these keys directly from the config;
    // synthetic TOML fixtures set them via `<extension>` children so
    // they flow through the HPXML resolver into the EquipmentConfig.
    // Numeric keys fail closed on malformed text; the two event-source keys
    // carry a string token and are read as text.
    for (element, config_key) in &[
        (&ACTIVE_POWER_W, "active_power_w"),
        (&ACTIVE_DURATION_S, "active_duration_s"),
        (&COOLDOWN_DURATION_S, "cooldown_duration_s"),
        (&EVENT_PROBABILITY_CONSTANT, "event_probability_constant"),
        (&EVENT_WINDOW_SCHEDULE_COL, "event_window_schedule_col"),
        (
            &EVENT_PROBABILITY_SCHEDULE_COL,
            "event_probability_schedule_col",
        ),
        (&SENSIBLE_GAIN_FRACTION, "sensible_gain_fraction"),
        (&LATENT_GAIN_FRACTION, "latent_gain_fraction"),
    ] {
        if let Some(val) = child_f64_in_system(ext, element, enclosing_id.as_deref())? {
            out.push((config_key.to_string(), json!(val)));
        }
    }
    for (element, config_key) in &[
        (&EVENT_WINDOW_SOURCE, "event_window_source"),
        (&EVENT_PROBABILITY_SOURCE, "event_probability_source"),
    ] {
        if let Some(val) = child_text(ext, element) {
            out.push((config_key.to_string(), json!(val)));
        }
    }

    Ok(out)
}

/// Asserts that the element at `path` is read as an `xs:boolean`: `1` and
/// `0` mean the same as `true` and `false`, which differ, and other text is
/// an `InvalidField` naming `path`. `read` parses a document holding `text`
/// in that element and returns what the element decides.
#[cfg(test)]
pub(crate) fn assert_reads_xs_boolean<T: PartialEq + std::fmt::Debug>(
    path: &'static str,
    read: impl Fn(&str) -> Result<T, super::HpxmlError>,
) {
    let yes = read("true").unwrap_or_else(|e| panic!("{path} true: {e:?}"));
    let no = read("false").unwrap_or_else(|e| panic!("{path} false: {e:?}"));
    assert_ne!(yes, no, "{path}: true and false must differ");
    assert_eq!(
        read("1").unwrap_or_else(|e| panic!("{path} 1: {e:?}")),
        yes,
        "{path}: 1"
    );
    assert_eq!(
        read(" 0 ").unwrap_or_else(|e| panic!("{path} 0: {e:?}")),
        no,
        "{path}: 0"
    );
    for bad in ["yes", "True1", ""] {
        match read(bad) {
            Err(super::HpxmlError::InvalidField { path: got, .. }) if got == path => {}
            other => panic!("{path} {bad:?}: expected InvalidField, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn temp_node(tag: &str, value: &str, units: Option<&str>) -> XmlNode {
        let mut attrs = HashMap::new();
        if let Some(u) = units {
            attrs.insert("units".to_string(), u.to_string());
        }
        XmlNode {
            name: tag.to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Temperature".to_string(),
                attrs,
                text: value.to_string(),
                children: vec![],
            }],
        }
    }

    #[test]
    fn child_temperature_c_fahrenheit() {
        let node = temp_node("Parent", "212", Some("F"));
        let c = child_temperature_c(&node).unwrap().unwrap();
        assert!((c - 100.0).abs() < 0.1);
    }

    #[test]
    fn child_temperature_c_celsius() {
        let node = temp_node("Parent", "25", Some("C"));
        let c = child_temperature_c(&node).unwrap().unwrap();
        assert!((c - 25.0).abs() < 1e-12);
    }

    #[test]
    fn child_temperature_c_unrecognized_unit_returns_none() {
        let node = temp_node("Parent", "300", Some("kelvin"));
        assert!(child_temperature_c(&node).unwrap().is_none());
    }

    #[test]
    fn child_temperature_c_no_units_assumes_fahrenheit() {
        let node = temp_node("Parent", "212", None);
        let c = child_temperature_c(&node).unwrap().unwrap();
        assert!((c - 100.0).abs() < 0.1);
    }

    // --- child_load_kwh / child_load_therms tests ---

    fn load_node(value: f64, units: Option<&str>) -> XmlNode {
        let mut children = vec![XmlNode {
            name: "Value".to_string(),
            attrs: HashMap::new(),
            text: value.to_string(),
            children: vec![],
        }];
        if let Some(u) = units {
            children.push(XmlNode {
                name: "Units".to_string(),
                attrs: HashMap::new(),
                text: u.to_string(),
                children: vec![],
            });
        }
        XmlNode {
            name: "Parent".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Load".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children,
            }],
        }
    }

    #[test]
    fn malformed_numeric_text_propagates_through_unit_aware_helpers() {
        for text in ["", "not-a-number", "NaN", "inf"] {
            let temperature = temp_node("WaterHeatingSystem", text, Some("F"));
            let err = child_temperature_c(&temperature)
                .expect_err("a malformed temperature must fail closed");
            assert!(
                matches!(err, super::super::HpxmlError::Parse(_)),
                "temperature {text:?}: {err}"
            );

            let root = crate::hpxml::building::parse_xml_document(&format!(
                "<Parent><Load><Value>{text}</Value><Units>kWh/year</Units></Load></Parent>"
            ))
            .expect("the annual-load XML must parse");
            for result in [
                child_annual_energy_j(&root).map(|value| value.map(|_| ())),
                child_annual_fuel_energy_j(&root).map(|value| value.map(|_| ())),
                child_annual_energy_with_carrier(&root).map(|value| value.map(|_| ())),
            ] {
                let err = result.expect_err("a malformed annual value must fail closed");
                let message = err.to_string();
                assert!(
                    matches!(err, super::super::HpxmlError::Parse(_))
                        && message.contains("Load")
                        && message.contains("Value")
                        && message.contains(&format!("'{text}'")),
                    "annual value {text:?}: got {message}"
                );
            }
        }
    }

    #[test]
    fn child_annual_energy_j_parses_kwh_year() {
        let node = load_node(2700.0, Some("kWh/year"));
        assert!((child_annual_energy_j(&node).unwrap().unwrap() - 2700.0 * 3.6e6).abs() < 1e-3);
    }

    #[test]
    fn child_annual_energy_j_converts_watts() {
        // 1000 W * 8760 h * 3600 s = 3.1536e10 J/year
        let node = load_node(1000.0, Some("W"));
        assert!((child_annual_energy_j(&node).unwrap().unwrap() - 3.1536e10).abs() < 1e4);
    }

    #[test]
    fn child_annual_energy_j_defaults_to_kwh_year_when_units_absent() {
        let node = load_node(500.0, None);
        assert!((child_annual_energy_j(&node).unwrap().unwrap() - 500.0 * 3.6e6).abs() < 1e-3);
    }

    #[test]
    fn child_annual_energy_j_rejects_unrecognized_unit() {
        let node = load_node(100.0, Some("gigajoules"));
        assert!(child_annual_energy_j(&node).unwrap().is_none());
    }

    #[test]
    fn child_annual_fuel_energy_j_parses_therm_year() {
        let node = load_node(500.0, Some("therm/year"));
        let got = child_annual_fuel_energy_j(&node).unwrap().unwrap();
        let want = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(500.0)
            .get::<uom::si::energy::joule>();
        assert!((got - want).abs() < 1e-6);
    }

    #[test]
    fn child_annual_fuel_energy_j_converts_btuh() {
        // 100000 Btuh over the year = 8760 therms/year, through the parent
        // factors.
        let node = load_node(100_000.0, Some("Btuh"));
        let got = child_annual_fuel_energy_j(&node).unwrap().unwrap();
        let want = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(8760.0)
            .get::<uom::si::energy::joule>();
        assert!((got - want).abs() < want * 1e-6);
    }

    #[test]
    fn child_annual_fuel_energy_j_rejects_unrecognized_unit() {
        let node = load_node(100.0, Some("MW"));
        assert!(child_annual_fuel_energy_j(&node).unwrap().is_none());
    }

    #[test]
    fn child_annual_energy_j_rejects_therm_units() {
        // cross-unit conversion intentionally NOT added here:
        // callers use child_annual_energy_j→Electric,
        // child_annual_fuel_energy_j→Gas for fuel type detection.
        let node = load_node(100.0, Some("therm/year"));
        assert!(child_annual_energy_j(&node).unwrap().is_none());
    }

    #[test]
    fn child_annual_energy_with_carrier_routes_each_declared_unit() {
        let kwh = load_node(100.0, Some("kWh/year"));
        let (carrier, j) = child_annual_energy_with_carrier(&kwh).unwrap().unwrap();
        assert_eq!(carrier, AnnualEnergyCarrier::Electric);
        assert!((j - 100.0 * 3.6e6).abs() < 1e-3);

        let watts = load_node(1000.0, Some("W"));
        let (carrier, j) = child_annual_energy_with_carrier(&watts).unwrap().unwrap();
        assert_eq!(carrier, AnnualEnergyCarrier::Electric);
        assert!((j - conv::power_watt_to_j_per_year(1000.0)).abs() < 1e-3);

        let therms = load_node(500.0, Some("therm/year"));
        let (carrier, j) = child_annual_energy_with_carrier(&therms).unwrap().unwrap();
        assert_eq!(carrier, AnnualEnergyCarrier::Fuel);
        let want = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(500.0)
            .get::<uom::si::energy::joule>();
        assert!((j - want).abs() < 1e-6);

        let btuh = load_node(100_000.0, Some("Btuh"));
        let (carrier, j) = child_annual_energy_with_carrier(&btuh).unwrap().unwrap();
        assert_eq!(carrier, AnnualEnergyCarrier::Fuel);
        assert!((j - conv::power_btuh_to_j_per_year(100_000.0)).abs() < 1e-3);

        // An absent `Units` is electric, the electric parser's default.
        let absent = load_node(500.0, None);
        let (carrier, j) = child_annual_energy_with_carrier(&absent).unwrap().unwrap();
        assert_eq!(carrier, AnnualEnergyCarrier::Electric);
        assert!((j - 500.0 * 3.6e6).abs() < 1e-3);
    }

    #[test]
    fn child_annual_energy_with_carrier_rejects_unknown_unit() {
        let node = load_node(100.0, Some("gigajoules"));
        assert!(child_annual_energy_with_carrier(&node).unwrap().is_none());
    }

    #[test]
    fn empty_annual_load_units_are_not_absent_units() {
        let node = load_node(100.0, Some(""));
        assert!(
            child_annual_energy_j(&node).unwrap().is_none(),
            "an empty electric unit is unrecognized, not the absent-unit default"
        );
        assert!(
            child_annual_fuel_energy_j(&node).unwrap().is_none(),
            "an empty fuel unit is unrecognized, not the absent-unit default"
        );
        assert!(
            child_annual_energy_with_carrier(&node).unwrap().is_none(),
            "an empty declared unit must not select a carrier"
        );
    }

    #[test]
    fn child_annual_fuel_energy_j_rejects_kwh_units() {
        // cross-unit conversion intentionally NOT added here:
        // callers use child_annual_energy_j→Electric,
        // child_annual_fuel_energy_j→Gas for fuel type detection.
        let node = load_node(2930.0, Some("kWh"));
        assert!(child_annual_fuel_energy_j(&node).unwrap().is_none());
    }

    // --- child_energy_j tests ---

    fn energy_node(child_name: &str, value: f64, units: Option<&str>) -> XmlNode {
        let mut children = vec![XmlNode {
            name: "Value".to_string(),
            attrs: HashMap::new(),
            text: value.to_string(),
            children: vec![],
        }];
        if let Some(u) = units {
            children.push(XmlNode {
                name: "Units".to_string(),
                attrs: HashMap::new(),
                text: u.to_string(),
                children: vec![],
            });
        }
        XmlNode {
            name: "Parent".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: child_name.to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children,
            }],
        }
    }

    #[test]
    fn child_energy_j_parses_kwh() {
        let node = energy_node("Usage", 100.0, Some("kWh"));
        let joules = child_energy_j(&node, &USAGE)
            .expect("a well-formed kWh value reads")
            .expect("the element is present");
        assert!((joules - 100.0 * 3.6e6).abs() < 1e-6);
    }

    #[test]
    fn child_energy_j_parses_wh() {
        let node = energy_node("Usage", 5000.0, Some("Wh"));
        let joules = child_energy_j(&node, &USAGE)
            .expect("a well-formed Wh value reads")
            .expect("the element is present");
        assert!(
            (joules - 5000.0 * 3600.0).abs() < 1e-6,
            "5000 Wh is 1.8e7 J"
        );
    }

    #[test]
    fn child_energy_j_converts_therms() {
        let node = energy_node("Usage", 10.0, Some("therm"));
        let expected = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(10.0)
            .get::<uom::si::energy::joule>();
        let joules = child_energy_j(&node, &USAGE)
            .expect("a well-formed therm value reads")
            .expect("the element is present");
        assert!((joules - expected).abs() < 1e-6);
    }

    #[test]
    fn child_energy_j_converts_therm_per_year() {
        let node = energy_node("Usage", 10.0, Some("therm/year"));
        let expected = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(10.0)
            .get::<uom::si::energy::joule>();
        let joules = child_energy_j(&node, &USAGE)
            .expect("a well-formed therm/year value reads")
            .expect("the element is present");
        assert!((joules - expected).abs() < 1e-6);
    }

    #[test]
    fn child_energy_j_distinguishes_absent_from_present_but_unusable() {
        // Absent element: `Ok(None)`, so the caller reports a missing field.
        let absent = energy_node("Other", 100.0, Some("kWh"));
        assert_eq!(child_energy_j(&absent, &USAGE), Ok(None));

        // Present but unusable: an error naming the received value, so the
        // caller reports an invalid field rather than a missing one.
        for (node, expected_value) in [
            (energy_node("Usage", 100.0, Some("gigajoules")), "100"),
            (energy_node("Usage", 0.0, Some("kWh")), "0"),
            (energy_node("Usage", -5.0, Some("kWh")), "-5"),
        ] {
            let err = child_energy_j(&node, &USAGE)
                .expect_err("a present but unusable value is an error");
            assert_eq!(err.value_received, expected_value);
        }
    }

    #[test]
    fn child_energy_j_rejects_missing_units_and_value() {
        let missing_units = energy_node("Usage", 100.0, None);
        assert!(child_energy_j(&missing_units, &USAGE).is_err());

        let mut no_value = energy_node("Usage", 100.0, Some("kWh"));
        no_value.children[0].children.retain(|n| n.name != "Value");
        let err = child_energy_j(&no_value, &USAGE).expect_err("a missing value is an error");
        assert_eq!(err.value_received, "");
    }

    fn multi_energy_node(child_name: &str, entries: &[(&str, Option<&str>)]) -> XmlNode {
        let children = entries
            .iter()
            .map(|(value, units)| {
                let mut fields = vec![XmlNode {
                    name: "Value".to_string(),
                    attrs: HashMap::new(),
                    text: (*value).to_string(),
                    children: vec![],
                }];
                if let Some(u) = units {
                    fields.push(XmlNode {
                        name: "Units".to_string(),
                        attrs: HashMap::new(),
                        text: (*u).to_string(),
                        children: vec![],
                    });
                }
                XmlNode {
                    name: child_name.to_string(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: fields,
                }
            })
            .collect();
        XmlNode {
            name: "Parent".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children,
        }
    }

    #[test]
    fn child_energy_j_selects_energy_unit_across_multiple_children() {
        // Published HPXML allows repeated NominalCapacity elements in {Ah, kWh}.
        // The energy reader must select the energy-unit child regardless of order.
        for entries in [
            [("200", Some("Ah")), ("75", Some("kWh"))],
            [("75", Some("kWh")), ("200", Some("Ah"))],
        ] {
            let node = multi_energy_node("NominalCapacity", &entries);
            let joules = child_energy_j(&node, &crate::hpxml::elements::NOMINAL_CAPACITY)
                .expect("a pair containing a valid kWh declaration must succeed")
                .expect("the element is present");
            assert!(
                (joules - 75.0 * 3.6e6).abs() < 1e-3,
                "expected 75 kWh in joules for {entries:?}, got {joules}"
            );
        }

        // A malformed kWh child paired with Ah must still fail naming the kWh value.
        let malformed = multi_energy_node(
            "NominalCapacity",
            &[("200", Some("Ah")), ("bad", Some("kWh"))],
        );
        let err = child_energy_j(&malformed, &crate::hpxml::elements::NOMINAL_CAPACITY)
            .expect_err("a malformed kWh child must be rejected");
        assert_eq!(err.value_received, "bad");

        // Ah-only remains fail-closed with a diagnostic naming kWh.
        let ah_only = multi_energy_node("NominalCapacity", &[("200", Some("Ah"))]);
        let err = child_energy_j(&ah_only, &crate::hpxml::elements::NOMINAL_CAPACITY)
            .expect_err("an Ah-only declaration has no usable energy capacity");
        assert_eq!(err.value_received, "200");
        assert!(
            err.reason.contains("kWh"),
            "Ah-only error must state a kWh declaration is required, got: {}",
            err.reason
        );
    }

    #[test]
    fn month_multipliers_emitted_only_once() {
        let xml = r#"<node>
          <extension>
            <MonthlyScheduleMultipliers>1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0</MonthlyScheduleMultipliers>
            <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1</WeekdayScheduleFractions>
          </extension>
        </node>"#;
        let root = crate::hpxml::building::parse_xml_document(xml).expect("parse test XML");

        let result = parse_schedule_extension_params(&root, "", "Test").expect("extension params");
        let month_count = result
            .iter()
            .filter(|(k, _)| k == "month_multipliers")
            .count();
        assert_eq!(
            month_count, 1,
            "month_multipliers should appear exactly once in output, found {month_count}"
        );
    }

    /// `parse_schedule_extension_params` reads a valid `UsageMultiplier`,
    /// rejects a malformed, non-finite or negative one with an `InvalidField`
    /// naming the prefixed element, and emits no key when it is absent.
    #[test]
    fn usage_multiplier_is_read_fail_closed() {
        let with = |value: &str| {
            let xml = format!(
                "<node><extension><UsageMultiplier>{value}</UsageMultiplier></extension></node>"
            );
            let root = crate::hpxml::building::parse_xml_document(&xml).expect("parse test XML");
            parse_schedule_extension_params(&root, "", "Test")
        };

        let params = with("2.5").expect("a valid multiplier reads");
        assert_eq!(
            params
                .iter()
                .find(|(k, _)| k == "usage_multiplier")
                .and_then(|(_, v)| v.as_f64()),
            Some(2.5)
        );

        for bad in ["abc", "NaN", "Inf", "-Inf", "-1.0"] {
            match with(bad).expect_err("a bad multiplier must fail") {
                super::super::HpxmlError::InvalidField {
                    path,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "extension/UsageMultiplier");
                    assert_eq!(value_received, bad);
                }
                other => panic!("{bad}: expected InvalidField naming the element, got {other:?}"),
            }
        }

        let absent = r#"<node><extension>
          <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1</WeekdayScheduleFractions>
        </extension></node>"#;
        let root = crate::hpxml::building::parse_xml_document(absent).expect("parse test XML");
        let params = parse_schedule_extension_params(&root, "", "Test")
            .expect("an absent multiplier is fine");
        assert!(!params.iter().any(|(k, _)| k == "usage_multiplier"));
    }

    // ── parse_fuel ──────────────────────────────────────────────────────

    #[test]
    fn parse_fuel_none_returns_err() {
        assert!(parse_fuel(None).is_err());
    }

    #[test]
    fn parse_fuel_valid_strings() {
        assert_eq!(parse_fuel(Some("electricity")).unwrap(), FuelType::Electric);
        assert_eq!(parse_fuel(Some("natural gas")).unwrap(), FuelType::Gas);
        assert_eq!(parse_fuel(Some("propane")).unwrap(), FuelType::Propane);
        assert_eq!(parse_fuel(Some("fuel oil")).unwrap(), FuelType::Oil);
        assert_eq!(parse_fuel(Some("wood")).unwrap(), FuelType::Wood);
        assert_eq!(
            parse_fuel(Some("wood pellets")).unwrap(),
            FuelType::WoodPellet
        );
        assert_eq!(parse_fuel(Some("coal")).unwrap(), FuelType::Coal);
    }

    #[test]
    fn parse_fuel_unrecognized_returns_err() {
        let result = parse_fuel(Some("district heating"));
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("unsupported FuelType"), "got: {err}");
    }

    #[test]
    fn parse_fuel_solar_returns_err() {
        let result = parse_fuel(Some("solar"));
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("unsupported FuelType"), "got: {err}");
    }

    #[test]
    fn parse_fuel_misspelled_returns_err() {
        let result = parse_fuel(Some("natuarl gas"));
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("unsupported FuelType"), "got: {err}");
    }

    #[test]
    fn parse_fuel_hydrogen_returns_err() {
        let result = parse_fuel(Some("hydrogen"));
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("unsupported FuelType"), "got: {err}");
    }

    #[test]
    fn parse_fuel_none_maps_to_none() {
        let result = parse_fuel(Some("none"));
        assert!(
            result.is_ok(),
            "\"none\" is a valid HPXML fuel type and must map to FuelType::None"
        );
        assert_eq!(result.unwrap(), FuelType::None);
    }

    /// `child_f64` reads a finite value as `Ok(Some)`, an absent element as
    /// `Ok(None)`, and a present but empty, malformed, or non-finite element
    /// as a `Parse` naming the parent element, the child element, the system
    /// id, and the raw text.
    #[test]
    fn child_f64_reads_valid_absent_and_malformed_leaves() {
        let parent_with_id = |children: Vec<XmlNode>| XmlNode {
            name: "HeatPump".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children,
        };
        let system_id = || XmlNode {
            name: "SystemIdentifier".to_string(),
            attrs: HashMap::from([("id".to_string(), "HP1".to_string())]),
            text: String::new(),
            children: vec![],
        };
        let numeric_child = |text: &str| XmlNode {
            name: "HeatingCapacity".to_string(),
            attrs: HashMap::new(),
            text: text.to_string(),
            children: vec![],
        };

        // Absent element: `Ok(None)`, never an error.
        let absent = parent_with_id(vec![system_id()]);
        assert_eq!(child_f64(&absent, &HEATING_CAPACITY).unwrap(), None);

        // Valid element: `Ok(Some)`.
        let valid = parent_with_id(vec![system_id(), numeric_child(" 12500 ")]);
        assert_eq!(
            child_f64(&valid, &HEATING_CAPACITY).unwrap(),
            Some(12_500.0)
        );

        for text in ["", "abc", "NaN", "inf", "-inf"] {
            let parent = parent_with_id(vec![system_id(), numeric_child(text)]);
            let err = child_f64(&parent, &HEATING_CAPACITY)
                .expect_err("a present but unusable numeric leaf must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("HeatPump")
                    && message.contains("HeatingCapacity")
                    && message.contains("HP1")
                    && message.contains(&format!("'{text}'")),
                "the error must name the parent, child, system id, and raw text {text:?}, \
                 got: {message}"
            );
        }
    }

    /// The event-based passthrough reads string event-source keys as text and
    /// numeric event keys as finite numbers; a malformed numeric key fails
    /// closed instead of silently becoming a string.
    #[test]
    fn schedule_extension_event_keys_split_string_from_numeric() {
        let xml = r#"<node><extension>
            <event_window_source>constant</event_window_source>
            <event_probability_source>column</event_probability_source>
            <event_probability_constant>0.3</event_probability_constant>
            <active_power_w>1500</active_power_w>
        </extension></node>"#;
        let root = crate::hpxml::building::parse_xml_document(xml).expect("parse test XML");
        let params = parse_schedule_extension_params(&root, "", "EventBasedLoad")
            .expect("valid event extension params read");
        let value = |key: &str| {
            params
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(value("event_window_source"), Some(json!("constant")));
        assert_eq!(value("event_probability_source"), Some(json!("column")));
        assert_eq!(
            value("event_probability_constant").and_then(|v| v.as_f64()),
            Some(0.3)
        );
        assert_eq!(
            value("active_power_w").and_then(|v| v.as_f64()),
            Some(1500.0)
        );

        let xml =
            r#"<node><extension><active_power_w>not-a-number</active_power_w></extension></node>"#;
        let root = crate::hpxml::building::parse_xml_document(xml).expect("parse test XML");
        let err = parse_schedule_extension_params(&root, "", "EventBasedLoad")
            .expect_err("a malformed numeric event key must fail closed");
        assert!(
            err.to_string().contains("active_power_w"),
            "the error names the numeric key, got: {err}"
        );
    }

    /// The three serde `FuelType::WoodPellet` round-trip spellings
    /// (normalized to lowercase) resolve to the wood-pellet fuel.
    #[test]
    fn parse_fuel_round_trips_wood_pellet_spellings() {
        for spelling in ["woodpellet", "wood_pellet", "wood pellet", "WoodPellet"] {
            assert_eq!(
                parse_fuel(Some(spelling)).unwrap(),
                FuelType::WoodPellet,
                "{spelling}"
            );
        }
    }
}
