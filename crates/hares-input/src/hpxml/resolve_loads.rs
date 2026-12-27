//! Scheduled loads, lighting, appliances, ventilation, and miscellaneous load resolution.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use hares_equipment::hvac::cooling_config::{DehumidifierConfig, DehumidifierType};
use hares_equipment::{EquipmentConfig, EvConfig, VentilationConfig};
use hares_types::{FuelType, Warning};

use super::HpxmlError;
use super::building::{Building, XmlNode};
use super::equipment::{EquipmentSpec, build_spec, build_typed_spec, canonical_instance_namer};
use super::resolve_pool::resolve_pool_and_spa_loads;
use super::ventilation::resolve_ventilation_fan;
use super::wet_appliance::{
    ClothesWasherInputs, DishwasherInputs, EriVersion, OccupancyInputs,
    calc_clothes_washer_energy_gpd, calc_dishwasher_energy_gpd,
};
use super::xml_helpers::{
    AnnualEnergyCarrier, child_annual_energy_j, child_annual_energy_with_carrier,
    child_annual_fuel_energy_j, child_bool, child_f64, child_f64_in_system, child_text, element_id,
    parse_fuel, parse_schedule_extension_params, parse_usage_multiplier,
};
use hares_physics::units as conv;

use super::elements::*;
use crate::defaults::DefaultsStore;

/// OCHRE EV fuel economy: 325 Wh per mile (for sedans), the parent's
/// 1000/325 miles per kWh written in SI (J/m) with uom.
fn ev_fuel_economy_j_per_m() -> f64 {
    (uom::si::f64::Energy::new::<uom::si::energy::watt_hour>(325.0)
        / uom::si::f64::Length::new::<uom::si::length::mile>(1.0))
    .get::<uom::si::force::newton>()
}
/// Fraction of dryer energy exhausted to outdoors when the dryer is vented,
/// and the sensible share of the rest, for every fuel and for the electric
/// and fuel input alike: OpenStudio-HPXML v1.12.0
/// `hotwater_appliances.rb` `calc_clothes_dryer_energy` (771-777).
const DRYER_EXHAUST_FRACTION_VENTED: f64 = 0.85;
const DRYER_SENSIBLE_SHARE: f64 = 0.90;
/// BTU per kWh conversion factor (1 kWh = 3412.141... BTU; rounded to 3412).
/// Used to convert kWh to BTU for gas dryer therm calculation.
/// Source: OCHRE hpxml.py parse_clothes_dryer.
const BTU_PER_KWH: f64 = 3412.0;

/// The appliance kinds the resolver dispatches on, as the declared
/// elements' identity: the loop's kinds name their elements, so the
/// dispatch matches the kind and never a raw string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplianceTag {
    ClothesWasher,
    ClothesDryer,
    Dishwasher,
    Refrigerator,
    Freezer,
    CookingRange,
    Microwave,
    Dehumidifier,
}

impl ApplianceTag {
    /// The declared element the kind's nodes carry: the loop reads the
    /// nodes through it.
    fn element(self) -> &'static super::elements::HpxmlElement {
        match self {
            Self::ClothesWasher => &CLOTHES_WASHER,
            Self::ClothesDryer => &CLOTHES_DRYER,
            Self::Dishwasher => &DISHWASHER,
            Self::Refrigerator => &REFRIGERATOR,
            Self::Freezer => &FREEZER,
            Self::CookingRange => &COOKING_RANGE,
            Self::Microwave => &MICROWAVE,
            Self::Dehumidifier => &DEHUMIDIFIER,
        }
    }
}

/// ANSI/RESNET 301-2014 §4.2.2.5.2: microwave oven default annual electric energy (kWh).
pub(crate) const MICROWAVE_DEFAULT_ANNUAL_KWH: f64 = 100.0;

/// The raw structural `NumberofBedrooms`, without the occupant adjustment:
/// the ceiling fan's omitted-count default reads this count directly, while
/// the other appliances read the occupant-adjusted count.
///
/// `NumberofBedrooms` is required input: OCHRE reads it with a direct index
/// and fails on absence (hpxml.py:263, `construction["NumberofBedrooms"]`),
/// so an absent field is an error naming it, never a substituted count.
fn resolve_raw_bedroom_count(details: &XmlNode) -> std::result::Result<f64, HpxmlError> {
    details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_BEDROOMS,
        ])
        .map(XmlNode::text_as_f64)
        .transpose()?
        .ok_or_else(|| HpxmlError::MissingField {
            path: "BuildingSummary/BuildingConstruction/NumberofBedrooms",
            system_kind: "BuildingConstruction",
            system_id: "Building".to_string(),
            reason: "the appliance energy formulas are sized by the bedroom count; OCHRE \
                     reads the field with a direct index and fails on absence \
                     (hpxml.py:263), so no count may be substituted for it",
        })
}

/// Resolve a bedroom count for appliance energy calculations.
///
/// OCHRE hpxml.py:791-800 adjusts the bedroom count by occupants and house
/// type and feeds the adjusted count to every appliance energy formula
/// (hpxml.py:1664). HARES applies the same adjustment: when
/// `NumberofResidents` is present the adjusted count replaces the raw
/// `NumberofBedrooms` entirely.
fn resolve_bedroom_count_for_appliances(details: &XmlNode) -> std::result::Result<f64, HpxmlError> {
    let n_bedrooms_raw = resolve_raw_bedroom_count(details)?;
    let n_occupants = details
        .path(&[&BUILDING_SUMMARY, &BUILDING_OCCUPANCY, &NUMBEROF_RESIDENTS])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let house_type = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &RESIDENTIAL_FACILITY_TYPE,
        ])
        .map(|n| n.text.trim().to_ascii_lowercase());
    let adjusted = adjusted_bedroom_count(n_occupants, house_type.as_deref(), n_bedrooms_raw);
    #[cfg(feature = "observe")]
    tracing::info!(
        bedroom_source = if n_occupants.is_some() {
            "adjusted from occupants and house type"
        } else {
            "HPXML NumberofBedrooms"
        },
        n_bedrooms = adjusted,
        n_occupants = n_occupants.unwrap_or(f64::NAN),
        "appliance bedroom count resolved"
    );
    Ok(adjusted)
}

/// OCHRE hpxml.py:791-800: the adjusted bedroom count the reference applies
/// to every appliance and water-heater draw energy formula, from occupants
/// and house type. With occupants present the raw `NumberofBedrooms` plays
/// no part in the formula; with them absent OCHRE cannot run, so HARES
/// keeps the raw count as its fallback.
pub(super) fn adjusted_bedroom_count(
    n_occupants: Option<f64>,
    house_type: Option<&str>,
    n_bedrooms_raw: f64,
) -> f64 {
    match n_occupants {
        Some(occ) => match house_type {
            Some("single-family attached" | "apartment unit") => (-0.68 + 1.09 * occ).max(0.0),
            // OCHRE raises on any other house type label (hpxml.py:799);
            // HARES falls back to the detached formula, the same pattern the
            // water-heater draw parse applies.
            _ => (-1.47 + 1.69 * occ).max(0.0),
        },
        None => n_bedrooms_raw,
    }
}

#[derive(Clone, Copy)]
struct ApplianceEnergyContext {
    n_bedrooms: f64,
    washer_rated_kwh: f64,
    washer_imef: f64,
    washer_capacity_ft3: f64,
}

fn resolve_appliance_energy_context(
    details: &XmlNode,
) -> Result<ApplianceEnergyContext, HpxmlError> {
    let n_bedrooms = resolve_bedroom_count_for_appliances(details)?;
    // OCHRE passes the actual ClothesWasher to parse_clothes_dryer. Missing
    // washer elements or fields take the reference's standard defaults.
    let washer_node = details
        .child(&APPLIANCES)
        .and_then(|appliances| appliances.children_named(&CLOTHES_WASHER).next());
    Ok(ApplianceEnergyContext {
        n_bedrooms,
        washer_rated_kwh: washer_node
            .map(|node| child_f64(node, &RATED_ANNUALK_WH))
            .transpose()?
            .flatten()
            .unwrap_or(400.0),
        washer_imef: washer_node
            .map(|node| child_f64(node, &INTEGRATED_MODIFIED_ENERGY_FACTOR))
            .transpose()?
            .flatten()
            .unwrap_or(1.0),
        washer_capacity_ft3: washer_node
            .map(|node| child_f64(node, &CAPACITY))
            .transpose()?
            .flatten()
            .unwrap_or(3.0),
    })
}

fn default_range_annual_energy(
    context: &ApplianceEnergyContext,
    fuel: FuelType,
    is_induction: bool,
) -> (Option<f64>, Option<f64>) {
    let burner_ef = if is_induction { 0.91 } else { 1.0 };
    let oven_ef = 1.0;
    if fuel == FuelType::Electric {
        let annual_kwh = burner_ef * oven_ef * (331.0 + 39.0 * context.n_bedrooms);
        (Some(annual_kwh * 3.6e6), None)
    } else {
        let annual_kwh = 22.6 + 2.7 * context.n_bedrooms;
        let annual_therm = oven_ef * (22.6 + 2.7 * context.n_bedrooms);
        let annual_gas_j =
            uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(annual_therm)
                .get::<uom::si::energy::joule>();
        (Some(annual_kwh * 3.6e6), Some(annual_gas_j))
    }
}

fn default_dryer_annual_energy(
    context: &ApplianceEnergyContext,
    fuel: FuelType,
    combined_energy_factor: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let cef = combined_energy_factor.unwrap_or(3.01);
    let washer_capacity = context.washer_capacity_ft3;
    let rmc = (0.97 * (washer_capacity / context.washer_imef) - context.washer_rated_kwh / 312.0)
        / ((2.0104 * washer_capacity + 1.4242) * 0.455)
        + 0.04;
    let acy = (164.0 + 46.5 * context.n_bedrooms)
        * ((3.0 * 2.08 + 1.59) / (washer_capacity * 2.08 + 1.59));
    let base_kwh = (((rmc - 0.04) * 100.0) / 55.5) * (8.45 / cef) * acy;
    if fuel == FuelType::Electric {
        (Some(base_kwh * 3.6e6), None)
    } else {
        // Gas dryer: ~7% electric parasitic, ~93% gas combustion.
        let annual_kwh = base_kwh * 0.07 * (3.73 / 3.30);
        let annual_therm = base_kwh * BTU_PER_KWH * (1.0 - 0.07) * (3.73 / 3.30) / 100_000.0;
        let annual_gas_j =
            uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(annual_therm)
                .get::<uom::si::energy::joule>();
        (Some(annual_kwh * 3.6e6), Some(annual_gas_j))
    }
}

/// Resolve the dryer's sensible and latent gain fractions from its venting.
/// Vented dryers exhaust 85% of their input energy outdoors; 90% of the
/// remainder is sensible heat.
pub fn default_clothes_dryer_gain_fractions(vented: bool) -> (f64, f64) {
    let frac_lost = if vented {
        DRYER_EXHAUST_FRACTION_VENTED
    } else {
        0.0
    };
    let sensible = (1.0 - frac_lost) * DRYER_SENSIBLE_SHARE;
    (sensible, 1.0 - sensible - frac_lost)
}

/// Resolve the cooking range's default annual electric and combustion energy
/// from the building's adjusted bedroom count.
///
/// # Errors
///
/// The bedroom-count or washer-field parse error from the building.
pub fn default_cooking_range_annual_energy(
    building: &Building,
    fuel: FuelType,
    is_induction: bool,
) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    let context = resolve_appliance_energy_context(&building.details_xml)?;
    Ok(default_range_annual_energy(&context, fuel, is_induction))
}

/// Resolve the clothes dryer's default annual electric and combustion energy
/// from the building's adjusted bedroom count and actual washer inputs.
///
/// # Errors
///
/// The bedroom-count or washer-field parse error from the building.
pub fn default_clothes_dryer_annual_energy(
    building: &Building,
    fuel: FuelType,
    combined_energy_factor: Option<f64>,
) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    let context = resolve_appliance_energy_context(&building.details_xml)?;
    Ok(default_dryer_annual_energy(
        &context,
        fuel,
        combined_energy_factor,
    ))
}

/// The `extension/UsageMultiplier` of a load element, 1.0 when absent.
///
/// A present value is validated fail-closed: a malformed, non-finite or
/// negative multiplier is an `InvalidField` rather than a silent 1.0.
fn usage_multiplier_of(node: &XmlNode, system_kind: &'static str) -> Result<f64, HpxmlError> {
    let Some(multiplier) = node
        .child(&EXTENSION)
        .and_then(|ext| ext.child(&USAGE_MULTIPLIER))
    else {
        return Ok(1.0);
    };
    let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
    parse_usage_multiplier(
        multiplier,
        "extension/UsageMultiplier",
        system_kind,
        &system_id,
    )
}

/// The occupancy inputs the OpenStudio-HPXML wet-appliance formulas read:
/// the raw `NumberofResidents` (the operational branch's driver, whose zero
/// value zeroes both appliances), the raw `NumberofBedrooms` with the
/// parser's 3-bedroom fallback (the Addendum 81 asset branch's input), and
/// whether the home is an apartment unit.
/// The wet appliance's apportionment inputs (OpenStudio-HPXML
/// hotwater_appliances.rb:474-487): `IsSharedAppliance` (defaulted false),
/// the system the appliance rides (`AttachedToWaterHeatingSystem`) and
/// whether it has its own hot-water distribution
/// (`AttachedToHotWaterDistribution` present).
fn insert_wet_appliance_apportionment(
    node: &XmlNode,
    tag: &str,
    params: &mut Map<String, Value>,
) -> Result<(), HpxmlError> {
    let (path, system_kind): (&'static str, &'static str) = if tag == "Dishwasher" {
        ("Dishwasher/IsSharedAppliance", "Dishwasher")
    } else {
        ("ClothesWasher/IsSharedAppliance", "Clothes Washer")
    };
    let is_shared = child_bool(node, &IS_SHARED_APPLIANCE, path, system_kind)?.unwrap_or(false);
    params.insert("is_shared_appliance".to_string(), json!(is_shared));
    if let Some(idref) = node
        .child(&ATTACHED_TO_WATER_HEATING_SYSTEM)
        .and_then(|c| c.attrs.get("idref").cloned())
    {
        params.insert("attached_water_heating_system_id".to_string(), json!(idref));
    }
    params.insert(
        "attached_hot_water_distribution".to_string(),
        json!(node.child(&ATTACHED_TO_HOT_WATER_DISTRIBUTION).is_some()),
    );
    Ok(())
}

fn wet_appliance_occupancy_inputs(details: &XmlNode) -> Result<OccupancyInputs, HpxmlError> {
    let n_occ = details
        .path(&[&BUILDING_SUMMARY, &BUILDING_OCCUPANCY, &NUMBEROF_RESIDENTS])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let nbeds = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_BEDROOMS,
        ])
        .map(XmlNode::text_as_f64)
        .transpose()?
        .unwrap_or(3.0);
    let is_apartment = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &RESIDENTIAL_FACILITY_TYPE,
        ])
        .map(|n| n.text.trim().to_ascii_lowercase())
        .as_deref()
        == Some("apartment unit");
    Ok(OccupancyInputs {
        n_occ,
        nbeds,
        is_apartment,
        eri_version: EriVersion::latest(),
    })
}

/// The ERI version the wet appliance equations branch on: the HPXML
/// `SoftwareInfo/extension/ERICalculation/Version`, `latest` when the HPXML
/// carries none (OpenStudio-HPXML `defaults.rb:31-34`). An unknown
/// spelling is a validation error naming it.
fn wet_appliance_eri_version(building: &Building) -> Result<EriVersion, HpxmlError> {
    match &building.eri_calculation_version {
        None => Ok(EriVersion::latest()),
        Some(raw) => EriVersion::parse(raw.trim()),
    }
}

/// The clothes washer's label inputs under OpenStudio-HPXML's
/// all-or-nothing default rule (`resources/defaults.rb:4207-4230`): the
/// whole set defaults together when `RatedAnnualkWh` is absent (the
/// version's `get_clothes_washer_values`), and a provided
/// `RatedAnnualkWh` means none of the label fields is defaulted — every
/// one the branch's algebra reads must be on the HPXML, the input
/// combination the reference's own algebra would otherwise crash on. The
/// rule binds the fields the branch reads: the pre-2019 label algebra
/// never reads `LabelUsage` (its cycles come from the bedrooms form), so
/// it keeps the version's 999 'unused' default when the HPXML omits it.
fn washer_label_inputs(
    node: &XmlNode,
    eri_version: EriVersion,
) -> Result<WasherLabelInputs, HpxmlError> {
    let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
    let require = |element: &'static super::elements::HpxmlElement| -> Result<f64, HpxmlError> {
        child_f64(node, element)?.ok_or_else(|| {
            HpxmlError::Parse(
                format!(
                    "Clothes Washer `{system_id}`: the HPXML provides RatedAnnualkWh, so \
                         no other label field is defaulted (defaults.rb:4207 defaults the \
                         whole set together): {} is required",
                    element.name
                )
                .into(),
            )
        })
    };
    if child_f64(node, &RATED_ANNUALK_WH)?.is_none() {
        let modern = matches!(eri_version, EriVersion::Y2019To2022 | EriVersion::Latest);
        return Ok(if modern {
            WasherLabelInputs {
                rated_annual_kwh: 400.0,
                capacity_ft3: 3.0,
                label_usage: 6.0,
                label_electric_rate: 0.12,
                label_gas_rate: 1.09,
                label_annual_gas_cost: 27.0,
            }
        } else {
            // get_clothes_washer_values, pre-2019A set.
            WasherLabelInputs {
                rated_annual_kwh: 704.0,
                capacity_ft3: 2.874,
                label_usage: 999.0,
                label_electric_rate: 0.08,
                label_gas_rate: 0.58,
                label_annual_gas_cost: 23.0,
            }
        });
    }
    let modern = matches!(eri_version, EriVersion::Y2019To2022 | EriVersion::Latest);
    Ok(WasherLabelInputs {
        rated_annual_kwh: require(&RATED_ANNUALK_WH)?,
        capacity_ft3: require(&CAPACITY)?,
        label_usage: match child_f64(node, &LABEL_USAGE)? {
            Some(usage) => usage,
            None if modern => require(&LABEL_USAGE)?,
            // The pre-2019A algebra never reads it: the version's default.
            None => 999.0,
        },
        label_electric_rate: require(&LABEL_ELECTRIC_RATE)?,
        label_gas_rate: require(&LABEL_GAS_RATE)?,
        label_annual_gas_cost: require(&LABEL_ANNUAL_GAS_COST)?,
    })
}

/// The clothes washer's label inputs.
struct WasherLabelInputs {
    rated_annual_kwh: f64,
    capacity_ft3: f64,
    label_usage: f64,
    label_electric_rate: f64,
    label_gas_rate: f64,
    label_annual_gas_cost: f64,
}

/// The dishwasher's label inputs under OpenStudio-HPXML's all-or-nothing
/// default rule (`resources/defaults.rb:4305-4319`): the whole set defaults
/// together when `PlaceSettingCapacity` is absent (the version's
/// `get_dishwasher_values`), and a provided `PlaceSettingCapacity` means no
/// label field is defaulted. With the place count on the HPXML, the rated
/// annual kWh falls back to 215 / EnergyFactor (the reference's
/// `calc_dishwasher_annual_kwh_from_ef`); neither present is the missing
/// input the reference's own algebra would crash on. The rule binds the
/// fields the branch reads: the pre-2019 energy-factor form reads no label
/// field, so each keeps the version's 999 'unused' default when the HPXML
/// omits it.
fn dishwasher_label_inputs(
    node: &XmlNode,
    eri_version: EriVersion,
) -> Result<DishwasherLabelInputs, HpxmlError> {
    let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
    let energy_factor = child_f64(node, &ENERGY_FACTOR)?;
    let modern = matches!(eri_version, EriVersion::Y2019To2022 | EriVersion::Latest);
    let label_field = |element: &'static super::elements::HpxmlElement| -> Result<f64, HpxmlError> {
        match child_f64(node, element)? {
            Some(value) => Ok(value),
            // The pre-2019A algebra reads no label field: the version's
            // 'unused' default.
            None if !modern => Ok(999.0),
            None => Err(HpxmlError::Parse(
                format!(
                    "Dishwasher `{system_id}`: the HPXML provides PlaceSettingCapacity, so \
                         no other label field is defaulted (defaults.rb:4305 defaults the \
                         whole set together): {} is required",
                    element.name
                )
                .into(),
            )),
        }
    };
    if child_f64(node, &PLACE_SETTING_CAPACITY)?.is_none() {
        return Ok(if modern {
            DishwasherLabelInputs {
                rated_annual_kwh: 467.0,
                place_setting_capacity: 12.0,
                energy_factor,
                label_usage: 4.0,
                label_electric_rate: 0.12,
                label_gas_rate: 1.09,
                label_annual_gas_cost: 33.12,
            }
        } else {
            // get_dishwasher_values, pre-2019A set: the label fields are
            // unused.
            DishwasherLabelInputs {
                rated_annual_kwh: 467.0,
                place_setting_capacity: 12.0,
                energy_factor,
                label_usage: 999.0,
                label_electric_rate: 999.0,
                label_gas_rate: 999.0,
                label_annual_gas_cost: 999.0,
            }
        });
    }
    let rated_annual_kwh = match child_f64(node, &RATED_ANNUALK_WH)? {
        Some(rated) => rated,
        None if energy_factor.is_some() => 215.0 / energy_factor.expect("checked above"),
        None => {
            return Err(HpxmlError::Parse(
                format!(
                    "Dishwasher `{system_id}`: with PlaceSettingCapacity present, either \
                     RatedAnnualkWh or EnergyFactor is required (the reference derives \
                     the rated value as 215 / EnergyFactor) and neither is on the HPXML"
                )
                .into(),
            ));
        }
    };
    Ok(DishwasherLabelInputs {
        rated_annual_kwh,
        place_setting_capacity: child_f64(node, &PLACE_SETTING_CAPACITY)?
            .expect("PlaceSettingCapacity checked above"),
        energy_factor,
        label_usage: label_field(&LABEL_USAGE)?,
        label_electric_rate: label_field(&LABEL_ELECTRIC_RATE)?,
        label_gas_rate: label_field(&LABEL_GAS_RATE)?,
        label_annual_gas_cost: label_field(&LABEL_ANNUAL_GAS_COST)?,
    })
}

/// The dishwasher's label inputs.
struct DishwasherLabelInputs {
    rated_annual_kwh: f64,
    place_setting_capacity: f64,
    energy_factor: Option<f64>,
    label_usage: f64,
    label_electric_rate: f64,
    label_gas_rate: f64,
    label_annual_gas_cost: f64,
}

pub(super) fn resolve_scheduled_loads(
    building: &Building,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let details = &building.details_xml;
    // The wet appliances' shared occupancy and ERI-version inputs, resolved
    // once: the ERI version comes from the HPXML header and can fail the
    // parse, so it is read before any spec is built.
    let mut occupancy_inputs = wet_appliance_occupancy_inputs(details)?;
    occupancy_inputs.eri_version = wet_appliance_eri_version(building)?;

    // Occupancy
    if let Some(occupancy) = details.path(&[&BUILDING_SUMMARY, &BUILDING_OCCUPANCY]) {
        let mut params = Map::new();
        if let Some(n) = child_f64(occupancy, &NUMBEROF_RESIDENTS)? {
            params.insert("number_of_occupants".to_string(), json!(n));
            #[cfg(feature = "observe")]
            tracing::info!(
                occupant_source = "HPXML NumberofResidents",
                n_occupants = n,
                "occupant count read directly from HPXML"
            );
        } else if let Some(n_bedrooms) = details
            .path(&[
                &BUILDING_SUMMARY,
                &BUILDING_CONSTRUCTION,
                &NUMBEROF_BEDROOMS,
            ])
            .map(XmlNode::text_as_f64)
            .transpose()?
        {
            // ANSI/RESNET 301-2014 §4.2.2.2.1: occupant count from bedrooms
            // (2 occupants for the first bedroom + 1 for each additional).
            // For n bedrooms this is 2 + (n - 1) = n + 1. This is the
            // standard derivation for an input that omits NumberofResidents,
            // so it is routine and logs at debug, not as a warning.
            let derived = n_bedrooms + 1.0;
            tracing::debug!(
                derived_occupants = derived,
                n_bedrooms = n_bedrooms,
                "NumberofResidents absent from HPXML; derived occupant count = \
                 NumberofBedrooms + 1 per ANSI/RESNET 301-2014 §4.2.2.2.1"
            );
            params.insert("number_of_occupants".to_string(), json!(derived));
            #[cfg(feature = "observe")]
            tracing::info!(
                occupant_source = "derived from bedrooms",
                n_occupants = derived,
                n_bedrooms = n_bedrooms,
                "occupant count imputed from bedroom count"
            );
        }
        for (k, v) in parse_schedule_extension_params(occupancy, "", "Occupancy")? {
            params.insert(k, v);
        }
        if !params.is_empty() {
            if !params.contains_key("number_of_occupants") {
                // Extension schedule params exist but neither NumberofResidents nor
                // NumberofBedrooms is present in HPXML. Default to 3 occupants —
                // ANSI/RESNET 301-2014 Table 4.2.2(1) Reference Home occupant count.
                tracing::warn!(
                    "BuildingOccupancy has extension schedule fractions but neither \
                     NumberofResidents nor NumberofBedrooms present in HPXML; \
                     defaulting to 3 occupants (ANSI/RESNET 301-2014 Table 4.2.2(1))"
                );
                warnings.push(Warning::new(
                    "hpxml",
                    "BuildingOccupancy has extension schedule fractions but neither \
                     NumberofResidents nor NumberofBedrooms is present in HPXML; \
                     defaulting to 3 occupants (ANSI/RESNET 301-2014 Table 4.2.2(1))",
                ));
                params.insert("number_of_occupants".to_string(), json!(3.0));
                #[cfg(feature = "observe")]
                tracing::info!(
                    occupant_source = "default 3 occupants",
                    "occupant count defaulted; neither HPXML field nor bedroom proxy available"
                );
            }
            specs.push(build_spec(
                "Occupancy".to_string(),
                FuelType::Electric,
                params,
                defaults,
            ));
        } else {
            return Err(HpxmlError::MissingField {
                path: "BuildingSummary/BuildingOccupancy/NumberofResidents",
                system_kind: "Occupancy",
                system_id: element_id(occupancy).unwrap_or_else(|| "unknown".to_string()),
                reason: "BuildingOccupancy carries neither NumberofResidents, nor a \
                         NumberofBedrooms proxy, nor schedule extension params; an \
                         occupancy entry that names no input is rejected, not skipped",
            });
        }
    }

    if let Some(appliances) = details.child(&APPLIANCES) {
        let energy_context = resolve_appliance_energy_context(details)?;
        let n_bedrooms = energy_context.n_bedrooms;

        for (kind, name) in [
            (ApplianceTag::ClothesWasher, "Clothes Washer"),
            (ApplianceTag::ClothesDryer, "Clothes Dryer"),
            (ApplianceTag::Dishwasher, "Dishwasher"),
            (ApplianceTag::Refrigerator, "Refrigerator"),
            (ApplianceTag::Freezer, "Freezer"),
            (ApplianceTag::CookingRange, "Cooking Range"),
            (ApplianceTag::Microwave, "Microwave"),
            (ApplianceTag::Dehumidifier, "Dehumidifier"),
        ] {
            let tag = kind.element();
            require_unique_appliance_ids(appliances, tag)?;
            let mut counter = 0u32;
            for node in appliances.children_named(tag) {
                counter += 1;
                let mut params = Map::new();
                let mut fuel = FuelType::Electric;
                // Default RatedAnnualkWh: washer=400, dishwasher=467, fridge=637+18*beds, freezer=319.8.
                // OCHRE falls back to these when HPXML omits the element.
                let default_kwh = match kind {
                    ApplianceTag::ClothesWasher => Some(400.0),
                    ApplianceTag::Dishwasher => Some(467.0),
                    ApplianceTag::Refrigerator => Some(637.0 + 18.0 * n_bedrooms),
                    ApplianceTag::Freezer => Some(319.8),
                    // The dryer, range, microwave and dehumidifier take their
                    // energy from explicit elements or their own formulas
                    // below, so no default is applied here and none is
                    // warned about before those stages run.
                    ApplianceTag::ClothesDryer
                    | ApplianceTag::CookingRange
                    | ApplianceTag::Microwave
                    | ApplianceTag::Dehumidifier => None,
                };
                let node_id = element_id(node);
                // The dehumidifier's product class fixes its 10 CFR 430
                // Appendix X1 integrated-energy-factor test condition. Parsed
                // once here so the missing-Type check below and the typed
                // config both read one value.
                let dehumidifier_type = if matches!(kind, ApplianceTag::Dehumidifier) {
                    parse_dehumidifier_type(node)?
                } else {
                    None
                };
                let rated_kwh = node
                    .child(&EXTENSION)
                    .map(|ext| child_f64_in_system(ext, &ADJUSTED_ANNUALK_WH, node_id.as_deref()))
                    .transpose()?
                    .flatten()
                    .or(child_f64(node, &RATED_ANNUALK_WH)?)
                    .or(default_kwh);
                if let Some(kwh) = rated_kwh {
                    // The HPXML element's RatedAnnualkWh is kWh; the raw key
                    // is J: one conversion at the write.
                    params.insert("annual_electric_j".to_string(), json!(kwh * 3.6e6));
                }
                // The declared `Load` unit names one carrier, so each annual
                // load is read once and routed to its energy key.
                let annual_load = child_annual_energy_with_carrier(node)?;
                if let Some((carrier, load_j)) = annual_load {
                    match carrier {
                        AnnualEnergyCarrier::Electric => {
                            params.insert("annual_electric_j".to_string(), json!(load_j));
                        }
                        AnnualEnergyCarrier::Fuel => {
                            fuel = FuelType::Gas;
                            params.insert("annual_gas_j".to_string(), json!(load_j));
                        }
                    }
                }
                let adjusted_annual_kwh = match annual_load {
                    Some((AnnualEnergyCarrier::Electric, load_j)) => Some(load_j / 3.6e6),
                    _ => node
                        .child(&EXTENSION)
                        .map(|ext| {
                            child_f64_in_system(ext, &ADJUSTED_ANNUALK_WH, node_id.as_deref())
                        })
                        .transpose()?
                        .flatten(),
                };
                // Explicit electric energy still takes the wet appliance's
                // occupancy and usage rules. A fuel Load supplies no electric energy.
                let electric_energy_applies =
                    !matches!(annual_load, Some((AnnualEnergyCarrier::Fuel, _)));
                if let Some(fuel_name) = child_text(node, &FUEL_TYPE) {
                    fuel = parse_fuel(Some(&fuel_name))?;
                }

                // Appliance-specific parameters
                match kind {
                    ApplianceTag::ClothesWasher => {
                        if let Some(capacity_ft3) = child_f64(node, &CAPACITY)? {
                            params.insert(
                                "capacity_m3".to_string(),
                                json!(conv::volume_ft3_to_m3(capacity_ft3)),
                            );
                        }
                        if let Some(usage) = child_f64(node, &LABEL_USAGE)? {
                            params.insert("label_usage_cycles_per_week".to_string(), json!(usage));
                        }
                        if let Some(imef) = child_f64(node, &INTEGRATED_MODIFIED_ENERGY_FACTOR)? {
                            params.insert("imef".to_string(), json!(imef));
                        }

                        // OpenStudio-HPXML v1.12.0 calc_clothes_washer_energy_gpd
                        // (hotwater_appliances.rb:824-888): the adjusted annual
                        // energy and the daily hot-water volume, from the
                        // cycles-per-year rule (operational in residents,
                        // the version's asset form otherwise), the label
                        // algebra and the rated value.
                        let washer_label = washer_label_inputs(node, occupancy_inputs.eri_version)?;
                        let inputs = ClothesWasherInputs {
                            rated_annual_kwh: washer_label.rated_annual_kwh,
                            capacity_ft3: washer_label.capacity_ft3,
                            label_usage: washer_label.label_usage,
                            label_electric_rate: washer_label.label_electric_rate,
                            label_gas_rate: washer_label.label_gas_rate,
                            label_annual_gas_cost: washer_label.label_annual_gas_cost,
                            usage_multiplier: usage_multiplier_of(node, name)?,
                            occupancy: occupancy_inputs,
                        };
                        let (annual_kwh, gpd) =
                            calc_clothes_washer_energy_gpd(&inputs, adjusted_annual_kwh);
                        insert_wet_appliance_apportionment(node, "ClothesWasher", &mut params)?;
                        tracing::debug!(
                            appliance = "Clothes Washer",
                            annual_electric_kwh = annual_kwh,
                            daily_hot_water_m3 = conv::volume_gal_to_m3(gpd),
                            "wet appliance hot water resolved (SI)",
                        );
                        if electric_energy_applies {
                            // The washer calc's annual energy is kWh; the raw
                            // key is J: one conversion at the write.
                            params
                                .insert("annual_electric_j".to_string(), json!(annual_kwh * 3.6e6));
                        }
                        params.insert(
                            "daily_hot_water_m3".to_string(),
                            json!(conv::volume_gal_to_m3(gpd)),
                        );

                        // Multi-phase cycle: fill, wash, rinse, spin.
                        params.insert("phase_len".to_string(), json!(4));
                        params.insert("phase_0_power_w".to_string(), json!(20.0));
                        params.insert("phase_0_duration_s".to_string(), json!(300.0));
                        params.insert("phase_1_power_w".to_string(), json!(400.0));
                        params.insert("phase_1_duration_s".to_string(), json!(900.0));
                        params.insert("phase_2_power_w".to_string(), json!(20.0));
                        params.insert("phase_2_duration_s".to_string(), json!(300.0));
                        params.insert("phase_3_power_w".to_string(), json!(800.0));
                        params.insert("phase_3_duration_s".to_string(), json!(600.0));
                    }
                    ApplianceTag::ClothesDryer => {
                        if let Some(cef) = child_f64(node, &COMBINED_ENERGY_FACTOR)? {
                            params.insert("combined_energy_factor".to_string(), json!(cef));
                        } else if let Some(ef) = child_f64(node, &ENERGY_FACTOR)? {
                            params.insert("energy_factor".to_string(), json!(ef));
                        }
                        let vented =
                            child_bool(node, &VENTED, "ClothesDryer/Vented", "Clothes Dryer")?
                                .unwrap_or(true);
                        // A fuel-fired dryer conveys its moisture and combustion
                        // products outside the building (IFGC 614.1).
                        if !vented && fuel != FuelType::Electric {
                            return Err(HpxmlError::InvalidField {
                                path: "ClothesDryer/Vented",
                                system_kind: "Clothes Dryer",
                                system_id: element_id(node)
                                    .unwrap_or_else(|| "unknown".to_string()),
                                value_received: "false".to_string(),
                                reason: "a fuel-fired clothes dryer must be vented to outdoors"
                                    .into(),
                            });
                        }
                        let (frac_sens, frac_lat) = default_clothes_dryer_gain_fractions(vented);
                        params.insert("sensible_gain_fraction".to_string(), json!(frac_sens));
                        params.insert("latent_gain_fraction".to_string(), json!(frac_lat));

                        // Default annual energy when HPXML doesn't provide it
                        // (OCHRE hpxml.py parse_clothes_dryer), using the actual
                        // washer inputs resolved from the building.
                        if !params.contains_key("annual_electric_j")
                            && !params.contains_key("annual_gas_j")
                        {
                            let cef = params
                                .get("combined_energy_factor")
                                .and_then(|v| v.as_f64())
                                .or_else(|| {
                                    params
                                        .get("energy_factor")
                                        .and_then(|v| v.as_f64())
                                        .map(|ef| ef / 1.15)
                                });
                            let (annual_electric_j, annual_gas_j) =
                                default_dryer_annual_energy(&energy_context, fuel, cef);
                            // The usage multiplier is applied once below,
                            // after both the explicit-energy and formula
                            // stages, so this base energy stays unscaled.
                            if let Some(joules) = annual_electric_j {
                                params.insert("annual_electric_j".to_string(), json!(joules));
                            }
                            if let Some(joules) = annual_gas_j {
                                params.insert("annual_gas_j".to_string(), json!(joules));
                            }
                        }
                    }
                    ApplianceTag::Dishwasher => {
                        if let Some(cap) = child_f64(node, &PLACE_SETTING_CAPACITY)? {
                            params.insert("place_setting_capacity".to_string(), json!(cap));
                        }
                        if let Some(usage) = child_f64(node, &LABEL_USAGE)? {
                            params.insert("label_usage_cycles_per_week".to_string(), json!(usage));
                        }

                        // OpenStudio-HPXML v1.12.0 calc_dishwasher_energy_gpd
                        // (hotwater_appliances.rb:607-675): the adjusted annual
                        // energy and the daily hot-water volume, from the
                        // cycles-per-year rule (operational in residents,
                        // the version's asset form otherwise), the label
                        // algebra and the rated value.
                        let dishwasher_label =
                            dishwasher_label_inputs(node, occupancy_inputs.eri_version)?;
                        let inputs = DishwasherInputs {
                            rated_annual_kwh: dishwasher_label.rated_annual_kwh,
                            place_setting_capacity: dishwasher_label.place_setting_capacity,
                            energy_factor: dishwasher_label.energy_factor,
                            label_usage: dishwasher_label.label_usage,
                            label_electric_rate: dishwasher_label.label_electric_rate,
                            label_gas_rate: dishwasher_label.label_gas_rate,
                            label_annual_gas_cost: dishwasher_label.label_annual_gas_cost,
                            usage_multiplier: usage_multiplier_of(node, name)?,
                            occupancy: occupancy_inputs,
                        };
                        let (annual_kwh, gpd) =
                            calc_dishwasher_energy_gpd(&inputs, adjusted_annual_kwh);
                        insert_wet_appliance_apportionment(node, "Dishwasher", &mut params)?;
                        tracing::debug!(
                            appliance = "Dishwasher",
                            annual_electric_kwh = annual_kwh,
                            daily_hot_water_m3 = conv::volume_gal_to_m3(gpd),
                            "wet appliance hot water resolved (SI)",
                        );
                        if electric_energy_applies {
                            // The dishwasher calc's annual energy is kWh; the raw
                            // key is J: one conversion at the write.
                            params
                                .insert("annual_electric_j".to_string(), json!(annual_kwh * 3.6e6));
                        }
                        params.insert(
                            "daily_hot_water_m3".to_string(),
                            json!(conv::volume_gal_to_m3(gpd)),
                        );

                        // Multi-phase cycle: fill, wash, drain, dry.
                        params.insert("phase_len".to_string(), json!(4));
                        params.insert("phase_0_power_w".to_string(), json!(50.0));
                        params.insert("phase_0_duration_s".to_string(), json!(120.0));
                        params.insert("phase_1_power_w".to_string(), json!(600.0));
                        params.insert("phase_1_duration_s".to_string(), json!(1200.0));
                        params.insert("phase_2_power_w".to_string(), json!(300.0));
                        params.insert("phase_2_duration_s".to_string(), json!(60.0));
                        params.insert("phase_3_power_w".to_string(), json!(800.0));
                        params.insert("phase_3_duration_s".to_string(), json!(900.0));
                    }
                    ApplianceTag::CookingRange => {
                        if !params.contains_key("annual_electric_j")
                            && !params.contains_key("annual_gas_j")
                        {
                            // OCHRE hpxml.py parse_cooking_range:1451-1461.
                            let is_induction = child_bool(
                                node,
                                &IS_INDUCTION,
                                "CookingRange/IsInduction",
                                "Cooking Range",
                            )?
                            .unwrap_or(false);
                            let (annual_electric_j, annual_gas_j) =
                                default_range_annual_energy(&energy_context, fuel, is_induction);
                            // The usage multiplier is applied once below,
                            // after both the explicit-energy and formula
                            // stages, so this base energy stays unscaled.
                            if let Some(joules) = annual_electric_j {
                                params.insert("annual_electric_j".to_string(), json!(joules));
                            }
                            if let Some(joules) = annual_gas_j {
                                params.insert("annual_gas_j".to_string(), json!(joules));
                            }
                        }
                    }
                    ApplianceTag::Microwave => {
                        if !params.contains_key("annual_electric_j") {
                            // ANSI/RESNET 301-2014 §4.2.2.5.2: microwave oven default.
                            // HPXML Microwave element typically carries RatedAnnualkWh or
                            // extension/AdjustedAnnualkWh; this arm applies the default only
                            // when neither is present. The usage multiplier is applied
                            // once below, after both stages.
                            let annual_kwh = MICROWAVE_DEFAULT_ANNUAL_KWH;
                            params
                                .insert("annual_electric_j".to_string(), json!(annual_kwh * 3.6e6));
                        }
                    }
                    ApplianceTag::Dehumidifier => {
                        if let Some(cap_pints_day) = child_f64(node, &CAPACITY)? {
                            // HPXML §Dehumidifier/Capacity is in US liquid pints/day per the HPXML 4.x schema
                            // annotation. 1 US liquid pint = 0.473176473 L (exact, NIST Handbook 44).
                            params.insert(
                                "capacity_liters_per_day".to_string(),
                                json!(cap_pints_day * 0.473_176_473),
                            );
                        }
                        if let Some(ef) = child_f64(node, &ENERGY_FACTOR)? {
                            params.insert("energy_factor".to_string(), json!(ef));
                        }
                        if let Some(ief) = child_f64(node, &INTEGRATED_ENERGY_FACTOR)? {
                            params.insert("integrated_energy_factor".to_string(), json!(ief));
                        }
                        if let Some(frac) = child_f64(node, &FRACTION_DEHUMIDIFICATION_LOAD_SERVED)?
                            .or(child_f64(node, &FRACTION_LOAD_SERVED)?)
                        {
                            params.insert("fraction_served".to_string(), json!(frac));
                        }
                        if let Some(setpoint) = child_f64(node, &DEHUMIDISTAT_SETPOINT)? {
                            let target_rh = if setpoint > 1.0 {
                                setpoint / 100.0
                            } else {
                                setpoint
                            };
                            params.insert("target_rh".to_string(), json!(target_rh));
                        }
                        if let Some(ty) = dehumidifier_type {
                            params.insert("dehumidifier_type".to_string(), json!(ty));
                        }
                    }
                    // Refrigerator and Freezer keep their annual energy
                    // unscaled: their `UsageMultiplier` flows through
                    // `parse_schedule_extension_params` below and
                    // `ScheduledLoad` applies it once at step time.
                    ApplianceTag::Refrigerator | ApplianceTag::Freezer => {}
                }

                // ClothesDryer, CookingRange and Microwave are non-ScheduledLoad
                // classes: their UsageMultiplier is folded into the resolved
                // annual energy once, uniformly across the explicit-element and
                // formula stages and across both carriers. ClothesWasher and
                // Dishwasher already apply it inside their wet-appliance calc;
                // Refrigerator and Freezer are ScheduledLoad classes whose
                // multiplier is applied at step time.
                if matches!(
                    kind,
                    ApplianceTag::ClothesDryer
                        | ApplianceTag::CookingRange
                        | ApplianceTag::Microwave
                ) {
                    let multiplier = usage_multiplier_of(node, name)?;
                    for key in ["annual_electric_j", "annual_gas_j"] {
                        if let Some(joules) = params.get(key).and_then(Value::as_f64) {
                            params.insert(key.to_string(), json!(joules * multiplier));
                        }
                    }
                }

                // Postcondition: after the explicit-energy and the
                // appliance-specific formula stages, a non-dehumidifier
                // appliance must carry some annual energy. Reaching here
                // means the appliance has neither an explicit energy element
                // nor a working formula, so it would silently simulate a
                // zero-load appliance.
                if !matches!(kind, ApplianceTag::Dehumidifier)
                    && !params.contains_key("annual_electric_j")
                    && !params.contains_key("annual_gas_j")
                {
                    let system_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
                    tracing::warn!(
                        appliance_tag = tag.name,
                        system_id = %system_id,
                        "appliance names no annual energy and its formula produced none; \
                         it will draw zero"
                    );
                    warnings.push(Warning::new(
                        "hpxml",
                        format!(
                            "{} `{system_id}`: no annual energy is available (no explicit \
                             energy element and no applicable formula), so the appliance \
                             draws zero",
                            tag.name
                        ),
                    ));
                }

                for (k, v) in parse_schedule_extension_params(node, "", name)? {
                    // Refrigerator and Freezer are ScheduledLoad classes: the
                    // multiplier flows through to the load and is applied at
                    // step time. The other equipment classes do not read a
                    // runtime multiplier, so leaving the key would be a dead
                    // parameter on a WetAppliance, EventBasedLoad or
                    // Dehumidifier spec.
                    if k == "usage_multiplier"
                        && !matches!(kind, ApplianceTag::Refrigerator | ApplianceTag::Freezer)
                    {
                        continue;
                    }
                    params.insert(k, v);
                }

                let is_non_primary_fridge = matches!(kind, ApplianceTag::Refrigerator)
                    && !child_bool(
                        node,
                        &PRIMARY_INDICATOR,
                        "Refrigerator/PrimaryIndicator",
                        "Refrigerator",
                    )?
                    .unwrap_or(true);
                let mut appliance_zone_key = None;
                if !matches!(kind, ApplianceTag::Dehumidifier) {
                    if node.child(&ATTACHED_TO_ZONE).is_some() {
                        let (zone_id, zone_key) = super::zone_controls::resolve_equipment_zone(
                            building, node, tag.name, false,
                        )?;
                        if let Some(zone_id) = zone_id {
                            params.insert("zone_id".to_string(), json!(zone_id));
                        }
                        appliance_zone_key = zone_key;
                    } else {
                        let location = child_text(node, &LOCATION).unwrap_or_else(|| {
                            default_appliance_location(
                                building,
                                matches!(kind, ApplianceTag::Freezer) || is_non_primary_fridge,
                            )
                            .to_string()
                        });
                        match appliance_site(building, tag.name, node, &location)? {
                            ApplianceSite::ConditionedSpace => {}
                            ApplianceSite::Zone(zone_id) => {
                                params.insert("zone_id".to_string(), json!(zone_id));
                                appliance_zone_key = building
                                    .zones
                                    .get(usize::from(zone_id.saturating_sub(1)))
                                    .map(|zone| zone.key.clone());
                            }
                            ApplianceSite::OutsideUnit => {
                                params.insert("sensible_gain_fraction".to_string(), json!(0.0));
                                params.insert("latent_gain_fraction".to_string(), json!(0.0));
                            }
                        }
                    }
                }

                let mut spec = build_spec(name.to_string(), fuel, params, defaults);
                spec.system_id = element_id(node);
                spec.zone_key = appliance_zone_key;
                if counter > 1 {
                    spec.instance_name = Some(canonical_instance_namer(name, counter as usize));
                }
                if is_non_primary_fridge {
                    spec.instance_name = Some(format!("{name} (Secondary)"));
                }
                if matches!(kind, ApplianceTag::Dehumidifier) {
                    // HPXML's Dehumidifier schema carries a `<Location>` element,
                    // but OpenStudio-HPXML's `apply_dehumidifiers` ignores it
                    // and places every dehumidifier in the conditioned space, so
                    // HARES follows. A building with no conditioned zone cannot
                    // host one, so the spec is rejected instead of silently
                    // landing on a guessed zone.
                    let (zone_id, zone_key) =
                        super::zone_controls::resolve_equipment_zone(building, node, name, true)?;
                    spec.zone_key = zone_key;
                    // The autosize rebuild reconstructs the typed config from
                    // the raw parameters, so the resolved conditioned zone must
                    // ride the params like every other equipment class.
                    if let Some(zone_id) = zone_id {
                        spec.parameters
                            .insert("zone_id".to_string(), json!(zone_id));
                    }
                    let energy_factor =
                        spec.parameters.get("energy_factor").and_then(Value::as_f64);
                    let integrated_energy_factor = spec
                        .parameters
                        .get("integrated_energy_factor")
                        .and_then(Value::as_f64);
                    // An IEF-only rating cannot be converted without its
                    // product class: fail closed with the canonical path
                    // rather than substituting a test condition.
                    if energy_factor.is_none()
                        && integrated_energy_factor.is_some()
                        && dehumidifier_type.is_none()
                    {
                        return Err(HpxmlError::MissingField {
                            path: "Dehumidifier/Type",
                            system_kind: "Dehumidifier",
                            system_id: spec
                                .system_id
                                .clone()
                                .unwrap_or_else(|| "unknown".to_string()),
                            reason: "an integrated_energy_factor-only dehumidifier must \
                                     declare its `<Type>` (`portable` or `whole-home`) to \
                                     fix the 10 CFR 430 Appendix X1 conversion test condition",
                        });
                    }
                    let cfg = DehumidifierConfig {
                        equipment_id: None,
                        zone_id,
                        capacity_liters_per_day: spec
                            .parameters
                            .get("capacity_liters_per_day")
                            .and_then(Value::as_f64),
                        energy_factor,
                        integrated_energy_factor,
                        dehumidifier_type,
                        fraction_served: spec
                            .parameters
                            .get("fraction_served")
                            .and_then(Value::as_f64),
                        target_rh: spec.parameters.get("target_rh").and_then(Value::as_f64),
                        part_load_curve_coeffs: None,
                        plf_min: None,
                        off_cycle_parasitic_load_w: None,
                        min_operating_temp_c: None,
                        max_operating_temp_c: None,
                    };
                    spec.typed_config = Some(EquipmentConfig::from_typed(
                        "Dehumidifier".to_string(),
                        "Dehumidifier".to_string(),
                        cfg,
                    )?);
                }
                specs.push(spec);
            }
        }
    }

    if let Some(lighting) = details.child(&LIGHTING) {
        let indoor_area_ft2 = conv::area_m2_to_ft2(conditioned_floor_area_m2(building));
        let foundation_area_ft2 = conv::area_m2_to_ft2(foundation_floor_area_m2(building));
        let garage_area_ft2 = conv::area_m2_to_ft2(garage_floor_area_m2(building));

        // BTreeMap (not HashMap): iteration below pushes one EquipmentSpec per
        // location, and spec order fixes the equipment step order — which in
        // turn fixes the float-summation order behind "Total Electric Power".
        // Sorted-key iteration keeps run-to-run output bit-identical.
        let mut by_location: BTreeMap<String, LightingFractions> = BTreeMap::new();
        for group in lighting.children_named(&LIGHTING_GROUP) {
            let location = child_text(group, &LOCATION)
                .unwrap_or_else(|| "interior".to_string())
                .to_ascii_lowercase();
            let frac = child_f64(group, &FRACTIONOF_UNITS_IN_LOCATION)?.unwrap_or(0.0);

            let entry = by_location.entry(location).or_default();
            // A group whose energy is stated directly (a Load) needs no
            // type: OS-HPXML's accounting reads the kWh and never the tier
            // (lighting.rb:27-33). A group whose FRACTION is stated with a
            // type no tier reads is an input defect: the fraction would be
            // silently unaccounted.
            let ty = lighting_group_type(group);
            match ty.as_deref() {
                Some("lightemittingdiode") => entry.led += frac,
                Some("compactfluorescent") => entry.compact_fluorescent += frac,
                Some("fluorescenttube") => entry.fluorescent_tube += frac,
                Some(other) => {
                    return Err(HpxmlError::InvalidField {
                        path: "LightingGroup/LightingType",
                        system_kind: "Lighting",
                        system_id: element_id(group).unwrap_or_else(|| "unknown".to_string()),
                        value_received: other.to_string(),
                        reason: "unrecognized lighting type; the light fraction would \
                                 not be accounted, so the group is rejected instead"
                            .into(),
                    });
                }
                None if frac != 0.0 => {
                    return Err(HpxmlError::MissingField {
                        path: "LightingGroup/LightingType",
                        system_kind: "Lighting",
                        system_id: element_id(group).unwrap_or_else(|| "unknown".to_string()),
                        reason: "a LightingGroup with a FractionofUnitsInLocation but \
                                 no LightingType would have its fraction silently \
                                 unaccounted; state the type or the group's Load",
                    });
                }
                None => {}
            }
            if let Some(annual_j) = child_annual_energy_j(group)? {
                entry.explicit_j = Some(annual_j);
            }
        }

        // The Lighting extension is shared by every location. Parse each
        // supported prefix once even if no group emits that location, so an
        // unused or skipped location cannot hide an invalid multiplier.
        let mut extension_params_by_prefix = BTreeMap::new();
        for prefix in ["Interior", "Exterior", "Garage"] {
            extension_params_by_prefix.insert(
                prefix,
                parse_schedule_extension_params(lighting, prefix, "Lighting")?,
            );
        }

        for (location, fractions) in by_location {
            let name = match location.as_str() {
                "interior" => "Indoor Lighting",
                "exterior" => "Exterior Lighting",
                "garage" => "Garage Lighting",
                "basement" => "Basement Lighting",
                other => {
                    return Err(HpxmlError::InvalidField {
                        path: "LightingGroup/Location",
                        system_kind: "Lighting",
                        system_id: element_id(lighting).unwrap_or_else(|| "unknown".to_string()),
                        value_received: other.to_string(),
                        reason: "unrecognized lighting location; no defaulting rule \
                                 exists for a location the input does not name"
                            .into(),
                    });
                }
            }
            .to_string();

            // Basement and Indoor Lighting share the Interior params.
            let extension_params = extension_params_by_prefix
                .get(lighting_extension_prefix(&location))
                .cloned()
                .expect("every lighting location has parsed extension params");

            // OCHRE hpxml.py:1695-1698: Basement Lighting is only created when
            // Foundation Type == "Finished Basement". Unconditioned foundations
            // (unfinished basements, crawlspaces, vented basements, slab-on-grade)
            // have no thermally-modeled basement zone, so routing lighting heat
            // gains to them incorrectly distributes zone-level HVAC loads.
            if location == "basement"
                && building.foundation_name.as_deref() != Some("Finished Basement")
            {
                #[cfg(feature = "observe")]
                tracing::info!(
                    target: "observe",
                    foundation_name = building.foundation_name,
                    basement_lighting_created = false,
                    "basement lighting skipped — foundation is not Finished Basement"
                );
                continue;
            }
            #[cfg(feature = "observe")]
            if location == "basement" {
                tracing::info!(
                    target: "observe",
                    foundation_name = building.foundation_name,
                    basement_lighting_created = true,
                    "basement lighting created — foundation is Finished Basement"
                );
            }

            // OCHRE hpxml.py:1703-1709: garage lighting is only created when a
            // garage is modeled. A separate Garage zone exists either from an
            // `Enclosure/Garages` element or from walls referencing garage
            // adjacency (ResStock style, where the zone carries no floor area
            // but OCHRE's wall-geometry-derived garage area is positive, so
            // the floor area alone must not gate this). A conditioned garage
            // (whether declared under `Enclosure/Garages` or referenced by a
            // `garage - conditioned` surface) instead merges into the
            // conditioned zone; its lighting must survive there because
            // LightingGroup/Location has no conditioned-garage spelling. HPXML
            // files commonly carry garage lighting groups even for houses
            // without any garage.
            let garage_zone_missing = location == "garage" && !has_garage_zone(building);
            let conditioned_garage = garage_zone_missing && building.conditioned_garage_merged;
            if garage_zone_missing && !conditioned_garage {
                #[cfg(feature = "observe")]
                tracing::info!(
                    target: "observe",
                    garage_lighting_created = false,
                    "garage lighting skipped — no garage is modeled"
                );
                continue;
            }
            #[cfg(feature = "observe")]
            if location == "garage" {
                tracing::info!(
                    target: "observe",
                    garage_lighting_created = true,
                    "garage lighting created — garage is modeled"
                );
            }

            let area_ft2 = match location.as_str() {
                "interior" | "exterior" => indoor_area_ft2,
                "garage" => garage_area_ft2,
                "basement" => foundation_area_ft2,
                other => unreachable!(
                    "lighting location '{other}' passed the name match above, so the \
                     two matches over the location must agree"
                ),
            };
            // OCHRE hpxml.py `add_simple_schedule_params(extension, prefix)`:
            // HPXML-provided weekday/weekend fractions and month multipliers
            // (e.g. `InteriorWeekdayScheduleFractions`) take precedence over
            // the Default Schedule Parameters profiles; the schedule injector
            // prefers them via `resolve_hpxml_profile`. The usage multiplier
            // flows through as a spec parameter so `ScheduledLoad` owns it:
            // folding it into `annual_electric_j` here would hide it from
            // `resolved_parameters()` and let a scenario override compound
            // instead of replace.
            let annual_j = match fractions.explicit_j {
                // The explicit Load is read in joules already.
                Some(explicit_j) => explicit_j,
                // One conversion at the write for the derived-kWh path.
                None => derive_lighting_annual_kwh(&location, area_ft2, &fractions) * 3.6e6,
            };

            let mut params = Map::new();
            if conditioned_garage {
                // Garage Lighting normally auto-routes to a Garage zone. The
                // explicit id preserves that heat in the merged conditioned
                // zone without changing the garage schedule or equipment class.
                let zone_id =
                    super::zone_controls::conditioned_zone_id(building, "Garage Lighting")?;
                params.insert("zone_id".to_string(), json!(zone_id));
            }
            params.insert("annual_electric_j".to_string(), json!(annual_j));
            for (key, value) in extension_params {
                params.insert(key, value);
            }
            specs.push(build_spec(name, FuelType::Electric, params, defaults));
        }

        if let Some(ceiling_fan) = lighting.child(&CEILING_FAN) {
            let mut params = Map::new();
            let n_fans = match child_f64(ceiling_fan, &COUNT)? {
                Some(count) => count,
                None => resolve_raw_bedroom_count(details)? + 1.0,
            };
            let system_id = element_id(ceiling_fan).unwrap_or_else(|| "unknown".to_string());
            if !n_fans.is_finite() || n_fans < 0.0 {
                return Err(HpxmlError::InvalidField {
                    path: "CeilingFan/Count",
                    system_kind: "Ceiling Fan",
                    system_id: system_id.clone(),
                    value_received: n_fans.to_string(),
                    reason: "the ceiling fan count must be non-negative".into(),
                });
            }
            let label_energy_use_w = child_f64(ceiling_fan, &LABEL_ENERGY_USE)?;
            let efficiency_cfm_per_w = ceiling_fan
                .path(&[&AIRFLOW, &EFFICIENCY])
                .map(XmlNode::text_as_f64)
                .transpose()?;
            if let Some(efficiency) = efficiency_cfm_per_w
                && !(efficiency.is_finite() && efficiency > 0.0)
            {
                return Err(HpxmlError::InvalidField {
                    path: "CeilingFan/Airflow/Efficiency",
                    system_kind: "Ceiling Fan",
                    system_id: system_id.clone(),
                    value_received: efficiency.to_string(),
                    reason: "the ceiling fan airflow efficiency must be positive".into(),
                });
            }
            if let Some(label) = label_energy_use_w
                && !(label.is_finite() && label >= 0.0)
            {
                return Err(HpxmlError::InvalidField {
                    path: "CeilingFan/LabelEnergyUse",
                    system_kind: "Ceiling Fan",
                    system_id: system_id.clone(),
                    value_received: label.to_string(),
                    reason: "the ceiling fan label energy use must be non-negative".into(),
                });
            }
            let n_residents = details
                .path(&[&BUILDING_SUMMARY, &BUILDING_OCCUPANCY, &NUMBEROF_RESIDENTS])
                .map(XmlNode::text_as_f64)
                .transpose()?;
            let annual_kwh = if n_residents == Some(0.0) {
                0.0
            } else if let Some(label_w) = label_energy_use_w {
                n_fans * label_w * 10.5 * 365.0 / 1000.0
            } else {
                let efficiency = efficiency_cfm_per_w.unwrap_or(3000.0 / 42.6);
                n_fans * 3000.0 / efficiency * 10.5 * 365.0 / 1000.0
            };
            params.insert("count".to_string(), json!(n_fans));
            // One conversion at the write: the fan algebra is kWh. The
            // usage multiplier flows through the extension params and is
            // applied once by `ScheduledLoad`.
            params.insert("annual_electric_j".to_string(), json!(annual_kwh * 3.6e6));
            for (key, value) in parse_schedule_extension_params(ceiling_fan, "", "Ceiling Fan")? {
                params.insert(key, value);
            }
            // `CeilingFan/extension` month multipliers take precedence; when
            // it omits them, the `Lighting/extension`
            // `CeilingFanMonthlyScheduleMultipliers` fallback applies. An
            // absent array must not be inserted as an empty one: the schedule
            // resolver reads its absence to fall back to the climate mask.
            if !params.contains_key("month_multipliers")
                && let Some(fallback) = read_extension_month_multipliers(
                    lighting.child(&EXTENSION),
                    "CeilingFan",
                    "Lighting/extension/CeilingFanMonthlyScheduleMultipliers",
                    "Ceiling Fan",
                    &system_id,
                )?
            {
                params.insert(
                    "month_multipliers".to_string(),
                    Value::Array(fallback.into_iter().map(Value::from).collect()),
                );
            }
            specs.push(build_spec(
                "Ceiling Fan".to_string(),
                FuelType::Electric,
                params,
                defaults,
            ));
        }
    }

    if let Some(misc_loads) = details.child(&MISC_LOADS) {
        for plug in misc_loads.children_named(&PLUG_LOAD) {
            let load_type = child_text(plug, &PLUG_LOAD_TYPE)
                .unwrap_or_else(|| "other".to_string())
                .to_ascii_lowercase();
            let (name, fuel) = match load_type.as_str() {
                "tv other" => ("TV", FuelType::Electric),
                "well pump" => ("Well Pump", FuelType::Electric),
                // The HPXML enumeration's own catch-all: it maps to MELs by
                // definition, so it is recognized and silent.
                "other" => ("MELs", FuelType::Electric),
                "electric vehicle charging" => {
                    // EV sizing deliberately does not consume UsageMultiplier,
                    // but a present value still crosses the same fail-closed
                    // validation boundary as every other plug load.
                    usage_multiplier_of(plug, "Electric Vehicle")?;
                    if let Some(annual_j) = child_annual_energy_j(plug)? {
                        // Splits the two EV size options from ResStock (matches OCHRE parse_ev).
                        // The read is J per year; the threshold is the parent's
                        // 1500 kWh converted once with uom.
                        let range_miles = if annual_j
                            < uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(1500.0)
                                .get::<uom::si::energy::joule>()
                        {
                            100.0
                        } else {
                            250.0
                        };
                        // OCHRE: capacity = range × fuel economy. The range
                        // is held in m, the capacity in J, and the fuel
                        // economy is 325 Wh per mile written in SI (J/m)
                        // with uom (the parent's 1000/325 miles per kWh).
                        let range_m =
                            uom::si::f64::Length::new::<uom::si::length::mile>(range_miles)
                                .get::<uom::si::length::meter>();
                        let battery_capacity_j = range_m * ev_fuel_economy_j_per_m();
                        let max_charging_power_w =
                            if range_miles < 175.0 { 7200.0 } else { 11500.0 };
                        let cfg = EvConfig {
                            equipment_id: None,
                            capacity_j: battery_capacity_j,
                            charging_level: Some("Level 2".to_string()),
                            max_charging_power_w,
                            charging_efficiency: None,
                            l1_current_a: None,
                            l1_voltage_v: None,
                            soc_max: None,
                            initial_soc: None,
                            battery_temp_c: None,
                            min_charge_temp_c: None,
                            full_power_temp_c: None,
                            heater_power_w: None,
                            heater_threshold_c: None,
                            thermal_mass_j_per_k: None,
                            ua_w_per_k: None,
                            n_series: None,
                            n_parallel: None,
                            cell_resistance_ohm: None,
                            v2l_enabled: None,
                            v2l_soc_reserve: None,
                            v2l_max_discharge_w: None,
                            v2g_enabled: None,
                            v2g_soc_reserve: None,
                            v2g_max_discharge_w: None,
                            chemistry: None,
                            fuel_economy_j_per_m: None,
                            ready_soc: None,
                            charging_strategy: None,
                            plug_in_policy: None,
                            power_limit_w: None,
                            initial_connection_state: None,
                            driver_mode: None,
                            power_factor: None,
                            charger_capacity_va: None,
                            cc_cv_transition_soc: None,
                            charging_priority: None,
                            discharge_respects_deadline: true,
                            der_1547: None,
                        };
                        specs.push(build_typed_spec(
                            "Electric Vehicle".to_string(),
                            FuelType::Electric,
                            cfg,
                            defaults,
                        )?);
                    }
                    continue;
                }
                other => {
                    tracing::warn!(
                        plug_load_type = other,
                        "Unrecognized PlugLoadType; treating as miscellaneous electric load (MELs)"
                    );
                    warnings.push(Warning::new(
                        "hpxml",
                        format!(
                            "PlugLoadType '{other}' is not a recognized HPXML value; \
                             treating it as miscellaneous electric load (MELs)"
                        ),
                    ));
                    ("MELs", FuelType::Electric)
                }
            };

            let mut params = Map::new();
            if let Some(kwh) = child_annual_energy_j(plug)? {
                params.insert("annual_electric_j".to_string(), json!(kwh));
            }
            for (k, v) in parse_schedule_extension_params(plug, "", name)? {
                params.insert(k, v);
            }
            specs.push(build_spec(name.to_string(), fuel, params, defaults));
        }

        for fuel_load in misc_loads.children_named(&FUEL_LOAD) {
            let system_id = element_id(fuel_load).unwrap_or_else(|| "unknown".to_string());
            let raw_type = child_text(fuel_load, &FUEL_LOAD_TYPE);
            let normalized = raw_type.as_deref().map(str::to_ascii_lowercase);
            let name: &'static str = match normalized.as_deref() {
                Some("grill") => "Gas Grill",
                Some("fireplace") => "Gas Fireplace",
                Some("lighting") => "Gas Lighting",
                None => {
                    return Err(HpxmlError::MissingField {
                        path: "MiscLoads/FuelLoad/FuelLoadType",
                        system_kind: "Fuel Load",
                        system_id,
                        reason: "a FuelLoad must specify FuelLoadType (grill, fireplace, or lighting)",
                    });
                }
                Some(_) => {
                    return Err(HpxmlError::InvalidField {
                        path: "MiscLoads/FuelLoad/FuelLoadType",
                        system_kind: "Fuel Load",
                        system_id,
                        value_received: raw_type.unwrap_or_default(),
                        reason: "unsupported FuelLoadType; only grill, fireplace, and lighting \
                                 have schedule and equipment mappings"
                            .into(),
                    });
                }
            };

            let mut params = Map::new();
            if let Some(therms) = child_annual_fuel_energy_j(fuel_load)? {
                params.insert("annual_gas_j".to_string(), json!(therms));
            }
            for (k, v) in parse_schedule_extension_params(fuel_load, "", name)? {
                params.insert(k, v);
            }
            specs.push(build_spec(
                name.to_string(),
                FuelType::Gas,
                params,
                defaults,
            ));
        }
    }

    // Pools, HotTubs, and Spas — delegated to resolve_pool module.
    resolve_pool_and_spa_loads(details, defaults, specs, warnings)?;
    Ok(())
}

pub(super) fn resolve_ventilation(
    building: &Building,
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), super::HpxmlError> {
    let Some(vent_fans) = details.path(&[&SYSTEMS, &MECHANICAL_VENTILATION, &VENTILATION_FANS])
    else {
        return Ok(());
    };

    for fan in vent_fans.children_named(&VENTILATION_FAN) {
        // Only include fans used for whole-building or seasonal cooling ventilation.
        let is_whole_building = child_bool(
            fan,
            &USED_FOR_WHOLE_BUILDING_VENTILATION,
            "VentilationFan/UsedForWholeBuildingVentilation",
            "Ventilation Fan",
        )?
        .unwrap_or(false);
        let is_seasonal_cooling = child_bool(
            fan,
            &USED_FOR_SEASONAL_COOLING_LOAD_REDUCTION,
            "VentilationFan/UsedForSeasonalCoolingLoadReduction",
            "Ventilation Fan",
        )?
        .unwrap_or(false);
        if !is_whole_building && !is_seasonal_cooling {
            continue;
        }

        let resolved = resolve_ventilation_fan(fan, warnings)?;
        let (zone_id, zone_key) = if fan.child(&ATTACHED_TO_ZONE).is_some() {
            super::zone_controls::resolve_equipment_zone(building, fan, "Ventilation Fan", false)?
        } else if building.is_multi_zone() {
            if building.has_zone_manifest {
                // A manifest binding may name the fan's zone; an unbound fan
                // fails closed at assembly.
                (None, None)
            } else {
                return Err(super::HpxmlError::Parse(
                    format!(
                        "Ventilation Fan '{}': a multi-zone building must bind each fan to its zone with <AttachedToZone idref=...> or a manifest zone binding; an unbound fan is never routed to the primary zone",
                        super::xml_helpers::element_id(fan)
                            .unwrap_or_else(|| "VentilationFan".to_string())
                    )
                    .into(),
                ));
            }
        } else {
            (None, None)
        };
        let cfg = VentilationConfig {
            equipment_id: None,
            zone_id,
            flow_rate_m3_s: resolved.flow_rate_m3_s.unwrap_or(0.0),
            fan_power_w: resolved.fan_power_w,
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness: resolved.sensible_effectiveness,
            latent_effectiveness: resolved.latent_effectiveness,
            bypass_temp_min_c: None,
            bypass_temp_max_c: None,
            bypass_indoor_min_temp_c: None,
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: Some(resolved.kind.ventilation_type().to_string()),
            balanced: Some(resolved.kind.is_balanced()),
            hours_in_operation: resolved.hours_in_operation,
        };
        let mut spec = build_typed_spec(
            "Ventilation Fan".to_string(),
            FuelType::Electric,
            cfg,
            defaults,
        )?;
        spec.system_id = super::xml_helpers::element_id(fan);
        spec.zone_key = zone_key;
        if let Some(zone_id) = zone_id {
            spec.parameters
                .insert("zone_id".to_string(), json!(zone_id));
        }
        specs.push(spec);
    }
    Ok(())
}

/// Same-type appliances are told apart by their SystemIdentifier ids (their
/// instance names number them by order), so when an HPXML lists more than
/// one of a type, each must carry a unique id.
fn require_unique_appliance_ids(
    appliances: &XmlNode,
    tag: &'static super::elements::HpxmlElement,
) -> Result<(), HpxmlError> {
    let ids: Vec<Option<String>> = appliances.children_named(tag).map(element_id).collect();
    if ids.len() < 2 {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::new();
    for id in &ids {
        let Some(id) = id else {
            return Err(HpxmlError::Parse(
                format!(
                    "{} {} elements need a SystemIdentifier id each to be told \
                     apart, but one has none",
                    ids.len(),
                    tag.name
                )
                .into(),
            ));
        };
        if !seen.insert(id) {
            return Err(HpxmlError::Parse(
                format!(
                    "duplicate SystemIdentifier id '{id}' among {} elements",
                    tag.name
                )
                .into(),
            ));
        }
    }
    Ok(())
}

/// Where an HPXML appliance gives its heat.
#[derive(Debug, PartialEq)]
enum ApplianceSite {
    /// The conditioned zone, which the load finds in the dwelling's zone map.
    ConditionedSpace,
    /// A modelled zone outside conditioned space, by its 1-based id.
    Zone(u16),
    /// Outside the dwelling unit: no gain to any zone.
    OutsideUnit,
}

/// Parse the canonical HPXML `<Dehumidifier><Type>` value into its product
/// class, case-insensitively. Absent -> `None`; empty or unrecognized ->
/// [`HpxmlError::InvalidField`]. The class fixes the 10 CFR 430 Appendix X1
/// integrated-energy-factor test condition used to convert an IEF rating.
fn parse_dehumidifier_type(node: &XmlNode) -> Result<Option<DehumidifierType>, HpxmlError> {
    let Some(raw) = child_text(node, &TYPE) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "portable" => Ok(Some(DehumidifierType::Portable)),
        "whole-home" => Ok(Some(DehumidifierType::WholeHome)),
        _ => Err(HpxmlError::InvalidField {
            path: "Dehumidifier/Type",
            system_kind: "Dehumidifier",
            system_id: element_id(node).unwrap_or_else(|| "unknown".to_string()),
            value_received: raw,
            reason: "must be `portable` or `whole-home` per the HPXML Dehumidifier \
                     schema and 10 CFR 430 Appendix X1"
                .into(),
        }),
    }
}

/// The default location of an appliance with no `Location`, as
/// OpenStudio-HPXML v1.12.0 `defaults.rb` sets it: conditioned space for
/// the washer, dryer, dishwasher, range and primary refrigerator (4204,
/// 4252, 4302, 4384, 4462); for a freezer or another refrigerator the first
/// of garage, unconditioned basement, conditioned basement and conditioned
/// space the building has (`get_freezer_or_extra_fridge_location`,
/// 5683-5697).
fn default_appliance_location(building: &Building, freezer_or_extra_fridge: bool) -> &'static str {
    if !freezer_or_extra_fridge {
        return "conditioned space";
    }
    if has_garage_zone(building) {
        return "garage";
    }
    match building.foundation_name.as_deref() {
        Some("Unfinished Basement") => "basement - unconditioned",
        Some("Finished Basement") => "basement - conditioned",
        _ => "conditioned space",
    }
}

/// The site of an appliance at an HPXML `location`. OpenStudio-HPXML
/// v1.12.0 places the conditioned locations in conditioned space and the
/// other modelled locations in their own space, and gives an appliance
/// outside the unit no space and no zone gain (`geometry.rb`
/// `get_space_from_location`, 1704-1716; `hpxml.rb` `conditioned_locations`,
/// 12311-12316; `hotwater_appliances.rb` zeroes the fractions when
/// `is_outside`). "living space" is the pre-v4 spelling of conditioned
/// space.
///
/// # Errors
///
/// A location that is not an HPXML appliance location, or one whose zone
/// the building does not model.
fn appliance_site(
    building: &Building,
    tag: &'static str,
    node: &XmlNode,
    location: &str,
) -> Result<ApplianceSite, HpxmlError> {
    let invalid = |reason: &'static str| HpxmlError::InvalidField {
        path: "Location",
        system_kind: tag,
        system_id: element_id(node).unwrap_or_else(|| "unknown".to_string()),
        value_received: location.to_string(),
        reason: reason.into(),
    };
    let zone_kind = match location.trim().to_ascii_lowercase().as_str() {
        "conditioned space"
        | "living space"
        | "basement - conditioned"
        | "crawlspace - conditioned"
        | "garage - conditioned" => return Ok(ApplianceSite::ConditionedSpace),
        "outside"
        | "other housing unit"
        | "other heated space"
        | "other multifamily buffer space"
        | "other non-freezing space" => return Ok(ApplianceSite::OutsideUnit),
        "garage" => hares_types::SpaceKind::Garage,
        "basement - unconditioned" | "crawlspace - vented" | "crawlspace - unvented" => {
            hares_types::SpaceKind::Foundation
        }
        "attic - vented" | "attic - unvented" => hares_types::SpaceKind::Attic,
        _ => return Err(invalid("not an HPXML appliance location")),
    };
    let mut matches = building
        .zones
        .iter()
        .enumerate()
        .filter(|(_, zone)| zone.kind == zone_kind)
        .map(|(idx, _)| idx);
    let idx = match (matches.next(), matches.next()) {
        (Some(idx), None) => idx,
        (None, _) => return Err(invalid("the building models no zone at this location")),
        (Some(_), Some(_)) => {
            return Err(invalid(
                "the building models more than one zone at this location; bind the appliance \
                 explicitly by zone key",
            ));
        }
    };
    u16::try_from(idx + 1)
        .map(ApplianceSite::Zone)
        .map_err(|_| invalid("zone index exceeds the zone id range"))
}

/// Default sensible and latent gain fractions per equipment name.
/// Returns (sensible_fraction, latent_fraction) of equipment power entering the zone.
///
/// Appliance, plug-load and ceiling-fan values are OpenStudio-HPXML v1.12.0's
/// for equipment inside the dwelling unit (`HPXMLtoOpenStudio/resources/`):
/// `hotwater_appliances.rb` gives the range `frac_lost` 0.20 with 0.90 of the
/// rest sensible when electric and 0.80 for any other fuel (577-584), the
/// washer `frac_lost` 0.70 and 0.90 sensible (871-874), the dishwasher
/// `frac_lost` 0.40 and 0.50 sensible (658-661), and refrigerators and
/// freezers all sensible (924-926); `defaults.rb` gives other plug loads
/// `frac_lost` 0.10 and 0.95 sensible (7524-7526) and televisions all
/// sensible (4797-4803); `hvac.rb` puts all ceiling fan power into
/// conditioned space as sensible heat (1629-1638). The dryer's split
/// depends on its venting and is set where the dryer is resolved.
pub fn default_gain_fractions(name: &str, fuel_type: FuelType) -> Option<(f64, f64)> {
    match name {
        "Cooking Range" => {
            if fuel_type == FuelType::Electric {
                Some((0.72, 0.08))
            } else {
                Some((0.64, 0.16))
            }
        }
        "Clothes Washer" => Some((0.27, 0.03)),
        "Dishwasher" => Some((0.30, 0.30)),
        "Refrigerator" | "Freezer" => Some((1.00, 0.00)),
        "MELs" | "Plug Loads" => Some((0.855, 0.045)),
        "TV" => Some((1.00, 0.00)),
        // All lighting power is sensible heat (`model.rb` `add_lights`: no
        // latent or lost fraction); its radiant and visible parts are set
        // from `default_radiant_share` and `default_visible_share`.
        "Indoor Lighting" | "Exterior Lighting" | "Basement Lighting" | "Garage Lighting"
        | "Lighting" => Some((1.00, 0.00)),
        // OCHRE: gas lighting and outdoor equipment → 0 zone gain.
        "Gas Lighting" => Some((0.00, 0.00)),
        "Ceiling Fan" => Some((1.00, 0.00)),
        "Ventilation Fan" => Some((1.00, 0.00)),
        // OCHRE hpxml.py:1461-1472: electric cooking range sensible ~0.72, latent ~0.08.
        // Microwave ovens have a similar fraction of input power entering the zone
        // as sensible heat; use the same split as an electric cooking range.
        "Microwave" => Some((0.72, 0.08)),
        // Outdoor equipment: well pump, grill, pool/hot tub, spa.
        "Well Pump" | "Gas Grill" | "Pool Heater" | "Hot Tub Heater" | "Pool Pump"
        | "Hot Tub Pump" | "Spa Pump" | "Spa Heater" => Some((0.00, 0.00)),
        // OCHRE: gas fireplace → (0.50, 0.10).
        "Gas Fireplace" => Some((0.50, 0.10)),
        // Equipment whose zone gains are modelled by its own model rather
        // than a default fraction here: the Occupancy spec carries only the
        // count and its schedule, and the dehumidifier computes its own
        // sensible and latent gains. No default applies and no warning is
        // due.
        "Occupancy" | "Dehumidifier" => None,
        other => {
            tracing::warn!(
                equipment_name = other,
                fuel_type = ?fuel_type,
                "No default gain fractions for equipment; gains may be zero"
            );
            None
        }
    }
}

/// The long-wave radiant share of an equipment's sensible heat, the rest
/// being convective: OpenStudio-HPXML v1.12.0 (`HPXMLtoOpenStudio/resources/`)
/// gives appliances `frac_radiant: 0.6 *` their sensible fraction
/// (`hotwater_appliances.rb` washer 80, dryer 121 and 132, dishwasher 172,
/// refrigerator 220, freezer 268, range 309 and 320), plug loads
/// (`misc_loads.rb` 89) and fuel loads (`misc_loads.rb` 186) the same, and
/// ceiling fans, all of whose power is sensible, `frac_radiant: 0.558`
/// (`hvac.rb` 1635). Lights in a space are `FractionRadiant` 0.6 of their
/// power (`model.rb` 249), all of it sensible.
pub fn default_radiant_share(name: &str) -> Option<f64> {
    match name {
        "Cooking Range" | "Clothes Washer" | "Clothes Dryer" | "Dishwasher" | "Refrigerator"
        | "Freezer" | "MELs" | "Plug Loads" | "TV" | "Gas Fireplace" | "Gas Grill"
        | "Gas Lighting" => Some(0.6),
        // OS-HPXML v1.12.0 models no microwave appliance, so a microwave a
        // BEopt/OCHRE-format input declares takes the plug-load radiant
        // split of the residual plug loads the reference keeps it inside:
        // `rad_frac = 0.6 * sens_frac` (`misc_loads.rb:89`), the same share
        // the appliances above take.
        "Microwave" => Some(0.6),
        "Ceiling Fan" => Some(0.558),
        "Indoor Lighting" | "Basement Lighting" | "Garage Lighting" | "Lighting" => Some(0.6),
        _ => None,
    }
}

/// The short-wave (visible) share of an equipment's sensible heat: lights
/// in a space are `FractionVisible` 0.2 of their power in OpenStudio-HPXML
/// v1.12.0 (`model.rb` 250), the rest of the 1.0 being 0.6 radiant and 0.2
/// convective. Exterior lights have no space and give no zone heat.
pub(super) fn default_visible_share(name: &str) -> Option<f64> {
    match name {
        "Indoor Lighting" | "Basement Lighting" | "Garage Lighting" | "Lighting" => Some(0.2),
        _ => None,
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct LightingFractions {
    led: f64,
    compact_fluorescent: f64,
    fluorescent_tube: f64,
    explicit_j: Option<f64>,
}

fn derive_lighting_annual_kwh(location: &str, area_ft2: f64, fractions: &LightingFractions) -> f64 {
    let f_led = fractions.led;
    let f_flr = fractions.compact_fluorescent + fractions.fluorescent_tube;
    let f_inc = (1.0 - f_led - f_flr).max(0.0);

    let e_led = 15.0 / 90.0;
    let e_flr = 15.0 / 60.0;
    let e_inc = 1.0;
    let adj = f_inc * e_inc + f_flr * e_flr + f_led * e_led;

    match location {
        "interior" | "basement" => {
            let base = 455.0 + 0.8 * area_ft2;
            (0.9 / 0.925 * base * adj) + (0.1 * base)
        }
        "exterior" => (100.0 + 0.05 * area_ft2) * adj,
        "garage" => 100.0 * adj,
        other => {
            tracing::warn!(
                lighting_location = other,
                "Unrecognized lighting location in derive_lighting_annual_kwh; \
                 falling back to interior formula"
            );
            (0.9 / 0.925 * (455.0 + 0.8 * area_ft2) * adj) + (0.1 * (455.0 + 0.8 * area_ft2))
        }
    }
}

fn lighting_group_type(group: &XmlNode) -> Option<String> {
    let ty = group.child(&LIGHTING_TYPE)?;
    ty.children.first().map(|n| n.name.to_ascii_lowercase())
}

/// The `<extension>` prefix a lighting location's schedule fractions and
/// usage multiplier carry. Basement lighting uses the interior schedule
/// fractions and `InteriorUsageMultiplier` (OCHRE hpxml.py:1695-1698,
/// matching the OpenStudio Schematron's `InteriorUsageMultiplier` rule).
fn lighting_extension_prefix(location: &str) -> &'static str {
    match location {
        "interior" | "basement" => "Interior",
        "exterior" => "Exterior",
        "garage" => "Garage",
        other => unreachable!(
            "lighting location '{other}' passed the name match above, so the \
             two matches over the location must agree"
        ),
    }
}

fn read_extension_month_multipliers(
    ext: Option<&XmlNode>,
    prefix: &str,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<Option<[f64; 12]>, HpxmlError> {
    let Some(ext) = ext else {
        return Ok(None);
    };
    let name = if prefix.is_empty() {
        MONTHLY_SCHEDULE_MULTIPLIERS.name.to_string()
    } else {
        format!("{prefix}{}", MONTHLY_SCHEDULE_MULTIPLIERS.name)
    };
    let Some(child) = ext.children.iter().find(|n| n.name == name) else {
        return Ok(None);
    };
    super::xml_helpers::parse_month_multipliers(child, path, system_kind, system_id)
}

fn conditioned_floor_area_m2(building: &Building) -> f64 {
    building
        .zones
        .iter()
        .filter(|z| z.kind == hares_types::SpaceKind::Indoor && z.is_conditioned())
        .filter_map(|z| z.floor_area_m2)
        .sum()
}

fn foundation_floor_area_m2(building: &Building) -> f64 {
    building
        .zones
        .iter()
        .find(|z| z.kind == hares_types::SpaceKind::Foundation)
        .and_then(|z| z.floor_area_m2)
        .unwrap_or(0.0)
}

fn garage_floor_area_m2(building: &Building) -> f64 {
    building
        .zones
        .iter()
        .find(|z| z.kind == hares_types::SpaceKind::Garage)
        .and_then(|z| z.floor_area_m2)
        .unwrap_or(0.0)
}

/// A separate Garage zone exists, regardless of whether its floor area is
/// populated (ResStock-style wall-referenced garages create the zone without
/// an area). A conditioned garage merged into the conditioned zone returns
/// false; garage lighting checks `building.conditioned_garage_merged` so its
/// energy is preserved in the conditioned zone instead of dropped. Mirrors
/// OCHRE's positive garage floor area gate in hpxml.py:1703-1709, which is
/// derived from garage wall geometry.
fn has_garage_zone(building: &Building) -> bool {
    building.models_garage()
}

#[cfg(test)]
mod tests {
    use super::super::building::{Site, Zone, parse_building, parse_xml_document};
    use super::super::test_support::{captured_debug, captured_warnings};
    use super::super::xml_helpers::assert_reads_xs_boolean;
    use super::*;
    use crate::defaults::DefaultsStore;

    fn conditioned_zone() -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }
    }

    fn foundation_zone() -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("foundation"),
            kind: hares_types::SpaceKind::Foundation,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }
    }

    fn garage_zone() -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("garage"),
            kind: hares_types::SpaceKind::Garage,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            ..conditioned_zone()
        }
    }

    #[test]
    fn appliance_sites_follow_openstudio_hpxml_locations() {
        let building = appliance_test_building("", vec![conditioned_zone(), garage_zone()]);
        let node = parse_xml_document("<Freezer/>").expect("parse freezer");
        let site = |location: &str| appliance_site(&building, "Freezer", &node, location);
        for location in [
            "conditioned space",
            "living space",
            "basement - conditioned",
            "crawlspace - conditioned",
            "garage - conditioned",
        ] {
            assert_eq!(site(location).unwrap(), ApplianceSite::ConditionedSpace);
        }
        for location in [
            "outside",
            "other housing unit",
            "other heated space",
            "other multifamily buffer space",
            "other non-freezing space",
        ] {
            assert_eq!(site(location).unwrap(), ApplianceSite::OutsideUnit);
        }
        assert_eq!(site("garage").unwrap(), ApplianceSite::Zone(2));
        assert!(
            site("basement - unconditioned").is_err(),
            "a location whose zone the building does not model is an error"
        );
        assert!(
            matches!(
                site("attic - conditioned"),
                Err(HpxmlError::InvalidField { .. })
            ),
            "the XSD does not permit a conditioned attic as an appliance location"
        );
        assert!(site("kitchen").is_err(), "not an HPXML appliance location");
    }

    /// Two zones of one kind make a location ambiguous: `appliance_site`
    /// fails closed instead of picking the first or last zone, matching the
    /// strict role lookup in the dwelling zone map.
    #[test]
    fn a_second_zone_of_a_kind_fails_closed_as_ambiguous() {
        let mut first_garage = garage_zone();
        first_garage.floor_area_m2 = Some(20.0);
        first_garage.key = hares_types::ZoneKey::from("garage_a");
        let mut second_garage = garage_zone();
        second_garage.floor_area_m2 = Some(40.0);
        second_garage.key = hares_types::ZoneKey::from("garage_b");
        let building =
            appliance_test_building("", vec![conditioned_zone(), first_garage, second_garage]);
        let node = parse_xml_document("<Freezer/>").expect("parse freezer");
        let err = appliance_site(&building, "Freezer", &node, "garage")
            .expect_err("two garages make the location ambiguous");
        assert!(err.to_string().contains("more than one zone"), "{err}");
    }

    fn try_resolve_appliances(
        appliances: &str,
        zones: Vec<Zone>,
    ) -> Result<Vec<EquipmentSpec>, HpxmlError> {
        let building = appliance_test_building(appliances, zones);
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )?;
        Ok(specs)
    }

    fn resolve_appliances(appliances: &str, zones: Vec<Zone>) -> Vec<EquipmentSpec> {
        try_resolve_appliances(appliances, zones).expect("appliances resolve")
    }

    fn appliance_param(
        appliances: &str,
        zones: Vec<Zone>,
        name: &str,
        key: &str,
    ) -> Result<Option<f64>, HpxmlError> {
        let specs = try_resolve_appliances(appliances, zones)?;
        let spec = specs.iter().find(|s| s.name == name).expect(name);
        Ok(param(spec, key))
    }

    fn param(spec: &EquipmentSpec, key: &str) -> Option<f64> {
        spec.parameters.get(key).and_then(Value::as_f64)
    }

    /// A garage appliance gives its heat to the garage zone; one outside the
    /// unit gives none; a freezer with no location goes to the garage when
    /// the building has one and to conditioned space otherwise, all sensible.
    #[test]
    fn appliances_give_their_heat_where_they_stand() {
        let specs = resolve_appliances(
            r#"<ClothesWasher><Location>garage</Location></ClothesWasher>
               <Dishwasher><Location>other housing unit</Location></Dishwasher>
               <Freezer/>"#,
            vec![conditioned_zone(), garage_zone()],
        );
        let find = |name: &str| specs.iter().find(|s| s.name == name).expect(name);
        let washer = find("Clothes Washer");
        assert_eq!(param(washer, "zone_id"), Some(2.0));
        assert_eq!(param(washer, "sensible_gain_fraction"), Some(0.27));
        let dishwasher = find("Dishwasher");
        assert_eq!(param(dishwasher, "sensible_gain_fraction"), Some(0.0));
        assert_eq!(param(dishwasher, "latent_gain_fraction"), Some(0.0));
        let freezer = find("Freezer");
        assert_eq!(param(freezer, "zone_id"), Some(2.0));
        assert_eq!(param(freezer, "sensible_gain_fraction"), Some(1.0));

        let specs = resolve_appliances("<Freezer/>", vec![conditioned_zone()]);
        let freezer = specs.iter().find(|s| s.name == "Freezer").expect("freezer");
        assert_eq!(param(freezer, "zone_id"), None);
        assert_eq!(param(freezer, "sensible_gain_fraction"), Some(1.0));
    }

    /// The HPXML extension's FracSensible and FracLatent land under the one
    /// parameter each fraction has, and the resolver's defaults leave them.
    #[test]
    fn extension_gain_fractions_take_the_parameter_names() {
        let specs = resolve_appliances(
            r"<Refrigerator><extension>
                <FracSensible>0.4</FracSensible><FracLatent>0.1</FracLatent>
              </extension></Refrigerator>",
            vec![conditioned_zone()],
        );
        let fridge = specs
            .iter()
            .find(|s| s.name == "Refrigerator")
            .expect("fridge");
        assert_eq!(param(fridge, "sensible_gain_fraction"), Some(0.4));
        assert_eq!(param(fridge, "latent_gain_fraction"), Some(0.1));
        assert!(!fridge.parameters.contains_key("frac_sensible"));
        assert!(!fridge.parameters.contains_key("frac_latent"));
    }

    #[test]
    fn non_electric_range_takes_the_fuel_split() {
        for fuel in [FuelType::Gas, FuelType::Propane, FuelType::Oil] {
            assert_eq!(
                default_gain_fractions("Cooking Range", fuel),
                Some((0.64, 0.16)),
                "{fuel:?}"
            );
        }
        assert_eq!(
            default_gain_fractions("Cooking Range", FuelType::Electric),
            Some((0.72, 0.08))
        );
    }

    #[test]
    fn television_and_ceiling_fan_heat_the_room() {
        for name in ["TV", "Ceiling Fan", "Freezer"] {
            assert_eq!(
                default_gain_fractions(name, FuelType::Electric),
                Some((1.0, 0.0)),
                "{name}"
            );
        }
    }

    /// The resolver carries the OpenStudio-HPXML radiant share of sensible
    /// heat, which the load applies to its final sensible fraction; a share
    /// already given is kept.
    #[test]
    fn resolver_carries_the_radiant_share() {
        let radiant = |name: &str, params: Map<String, Value>| {
            param(
                &build_spec(
                    name.to_string(),
                    FuelType::Electric,
                    params,
                    &DefaultsStore::empty(),
                ),
                "radiant_share_of_sensible",
            )
        };
        for name in ["Clothes Washer", "TV", "Refrigerator", "Indoor Lighting"] {
            assert_eq!(radiant(name, Map::new()), Some(0.6), "{name}");
        }
        assert_eq!(radiant("Ceiling Fan", Map::new()), Some(0.558));
        let mut explicit = Map::new();
        explicit.insert("radiant_share_of_sensible".to_string(), json!(0.1));
        assert_eq!(radiant("Dishwasher", explicit), Some(0.1));
        assert_eq!(radiant("Exterior Lighting", Map::new()), None);
    }

    /// Lights in a space give 0.2 of their power as visible short-wave
    /// radiation; nothing else does.
    #[test]
    fn lighting_carries_a_visible_part() {
        let visible = |name: &str| {
            param(
                &build_spec(
                    name.to_string(),
                    FuelType::Electric,
                    Map::new(),
                    &DefaultsStore::empty(),
                ),
                "visible_share_of_sensible",
            )
        };
        for name in ["Indoor Lighting", "Basement Lighting", "Garage Lighting"] {
            assert_eq!(visible(name), Some(0.2), "{name}");
        }
        for name in ["Exterior Lighting", "Cooking Range", "MELs"] {
            assert_eq!(visible(name), None, "{name}");
        }
    }

    #[test]
    fn unvented_fuel_fired_dryer_is_rejected() {
        let building = appliance_test_building(
            "<ClothesDryer><FuelType>natural gas</FuelType><Vented>false</Vented></ClothesDryer>",
            vec![conditioned_zone()],
        );
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an unvented gas dryer has no flue");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "ClothesDryer/Vented",
                    ..
                }
            ),
            "got: {err:?}"
        );
    }

    #[test]
    fn dryer_vented_is_an_xs_boolean() {
        let dryer = |fuel: &str, vented: &str| {
            appliance_param(
                &format!(
                    "<ClothesDryer><FuelType>{fuel}</FuelType><Vented>{vented}</Vented></ClothesDryer>"
                ),
                vec![conditioned_zone()],
                "Clothes Dryer",
                "sensible_gain_fraction",
            )
        };
        assert_reads_xs_boolean("ClothesDryer/Vented", |v| dryer("electricity", v));
        assert_eq!(
            dryer("natural gas", "1").expect("a vented gas dryer"),
            dryer("electricity", "true").expect("a vented electric dryer")
        );
    }

    #[test]
    fn range_induction_is_an_xs_boolean() {
        assert_reads_xs_boolean("CookingRange/IsInduction", |v| {
            appliance_param(
                &format!(
                    "<CookingRange><FuelType>electricity</FuelType><IsInduction>{v}</IsInduction></CookingRange>"
                ),
                vec![conditioned_zone()],
                "Cooking Range",
                "annual_electric_j",
            )
        });
    }

    #[test]
    fn refrigerator_primary_indicator_is_an_xs_boolean() {
        assert_reads_xs_boolean("Refrigerator/PrimaryIndicator", |v| {
            appliance_param(
                &format!("<Refrigerator><PrimaryIndicator>{v}</PrimaryIndicator></Refrigerator>"),
                vec![conditioned_zone(), garage_zone()],
                "Refrigerator",
                "zone_id",
            )
        });
    }

    #[test]
    fn ventilation_fan_uses_are_xs_booleans() {
        for (element, path) in [
            (
                "UsedForWholeBuildingVentilation",
                "VentilationFan/UsedForWholeBuildingVentilation",
            ),
            (
                "UsedForSeasonalCoolingLoadReduction",
                "VentilationFan/UsedForSeasonalCoolingLoadReduction",
            ),
        ] {
            assert_reads_xs_boolean(path, |v| {
                let details = parse_xml_document(&format!(
                    "<BuildingDetails><Systems><MechanicalVentilation><VentilationFans>\
                     <VentilationFan><{element}>{v}</{element}><FanType>exhaust only</FanType>\
                     <RatedFlowRate>50</RatedFlowRate><FanPower>10</FanPower></VentilationFan>\
                     </VentilationFans></MechanicalVentilation></Systems></BuildingDetails>"
                ))
                .expect("xml");
                let mut specs = Vec::new();
                let building =
                    building_with_details("<BuildingDetails/>", vec![conditioned_zone()]);
                resolve_ventilation(
                    &building,
                    &details,
                    &DefaultsStore::empty(),
                    &mut specs,
                    &mut Vec::new(),
                )?;
                Ok(specs.len())
            });
        }
    }

    #[test]
    fn gain_fractions_spa_pump_and_heater_are_zero() {
        assert_eq!(
            default_gain_fractions("Spa Pump", FuelType::Electric),
            Some((0.0, 0.0))
        );
        assert_eq!(
            default_gain_fractions("Spa Heater", FuelType::Electric),
            Some((0.0, 0.0))
        );
    }

    #[test]
    fn refrigerator_adjusted_annual_kwh_preferred() {
        let xml = r#"<Refrigerator>
          <RatedAnnualkWh>500</RatedAnnualkWh>
          <extension>
            <AdjustedAnnualkWh>420</AdjustedAnnualkWh>
          </extension>
        </Refrigerator>"#;
        let node = parse_xml_document(xml).expect("parse");
        let ext = node.child(&EXTENSION).unwrap();
        let adjusted = child_f64(ext, &ADJUSTED_ANNUALK_WH).unwrap();
        assert_eq!(adjusted, Some(420.0));
        let rated = child_f64(&node, &RATED_ANNUALK_WH).unwrap();
        assert_eq!(rated, Some(500.0));
        // The combined lookup should prefer adjusted.
        let result = node
            .child(&EXTENSION)
            .map(|e| child_f64(e, &ADJUSTED_ANNUALK_WH))
            .transpose()
            .unwrap()
            .flatten()
            .or(child_f64(&node, &RATED_ANNUALK_WH).unwrap());
        assert_eq!(result, Some(420.0));
    }

    #[test]
    fn refrigerator_falls_back_to_rated_kwh() {
        let xml = r#"<Refrigerator>
          <RatedAnnualkWh>500</RatedAnnualkWh>
        </Refrigerator>"#;
        let node = parse_xml_document(xml).expect("parse");
        let result = node
            .child(&EXTENSION)
            .map(|e| child_f64(e, &ADJUSTED_ANNUALK_WH))
            .transpose()
            .unwrap()
            .flatten()
            .or(child_f64(&node, &RATED_ANNUALK_WH).unwrap());
        assert_eq!(result, Some(500.0));
    }

    #[test]
    fn bedroom_count_from_hpxml_numberofbedrooms() {
        let details = parse_xml_document(
            r#"<BuildingDetails>
                <BuildingSummary>
                    <BuildingConstruction>
                        <NumberofBedrooms>4</NumberofBedrooms>
                    </BuildingConstruction>
                </BuildingSummary>
            </BuildingDetails>"#,
        )
        .expect("parse");
        assert_eq!(
            resolve_bedroom_count_for_appliances(&details).expect("bedroom count resolves"),
            4.0
        );
    }

    #[test]
    fn bedroom_count_derived_from_residents() {
        let details = parse_xml_document(
            r#"<BuildingDetails>
                <BuildingSummary>
                    <BuildingConstruction>
                        <NumberofBedrooms>4</NumberofBedrooms>
                    </BuildingConstruction>
                    <BuildingOccupancy>
                        <NumberofResidents>3</NumberofResidents>
                    </BuildingOccupancy>
                </BuildingSummary>
            </BuildingDetails>"#,
        )
        .expect("parse");
        // OCHRE hpxml.py:794-797: occupants present, house type unknown in
        // this fragment, so the detached branch applies: -1.47 + 1.69*3.
        assert_eq!(
            resolve_bedroom_count_for_appliances(&details).expect("bedroom count resolves"),
            -1.47 + 1.69 * 3.0
        );
    }

    #[test]
    fn bedroom_count_without_numberofbedrooms_errors_naming_the_field() {
        // OCHRE reads NumberofBedrooms with a direct index and fails on
        // absence (hpxml.py:263: `construction["NumberofBedrooms"]`): the
        // field is required input and no count may be substituted for it.
        let details = parse_xml_document(
            r#"<BuildingDetails>
                <BuildingSummary>
                    <BuildingConstruction>
                        <ConditionedFloorArea>2000</ConditionedFloorArea>
                    </BuildingConstruction>
                </BuildingSummary>
            </BuildingDetails>"#,
        )
        .expect("parse");
        let err = resolve_bedroom_count_for_appliances(&details)
            .expect_err("an absent NumberofBedrooms must fail the resolve");
        let shown = err.to_string();
        assert!(
            shown.contains("NumberofBedrooms"),
            "the error names the required field: {shown}"
        );
    }

    #[test]
    fn an_appliance_resolve_without_numberofbedrooms_errors_naming_the_field() {
        // The appliance energy formulas are sized by the bedroom count; a
        // resolve over a building whose construction names no
        // NumberofBedrooms fails naming the field instead of sizing the
        // appliances from a stand-in count.
        let details = parse_xml_document(
            "<BuildingDetails><Appliances>\
             <ClothesWasher><Location>living space</Location></ClothesWasher>\
             </Appliances></BuildingDetails>",
        )
        .expect("parse appliance details");
        let building = Building {
            details_xml: details,
            ..appliance_test_building("", vec![conditioned_zone()])
        };
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an absent NumberofBedrooms must fail the appliance resolve");
        assert!(
            err.to_string().contains("NumberofBedrooms"),
            "the error names the required field: {err}"
        );
    }

    #[test]
    fn bedroom_count_derived_minimum_is_1() {
        // NumberofResidents=1, no house type: the detached branch
        // (OCHRE hpxml.py:794-795) floored at 0 occupants.
        let details = parse_xml_document(
            r#"<BuildingDetails>
                <BuildingSummary>
                    <BuildingConstruction>
                        <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                    <BuildingOccupancy>
                        <NumberofResidents>1</NumberofResidents>
                    </BuildingOccupancy>
                </BuildingSummary>
            </BuildingDetails>"#,
        )
        .expect("parse");
        assert_eq!(
            resolve_bedroom_count_for_appliances(&details).expect("bedroom count resolves"),
            -1.47 + 1.69
        );
    }

    #[test]
    fn occupancy_derived_from_bedrooms_when_residents_absent() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingOccupancy>
                      <extension>
                        <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.4,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.4,0.4,0.2,0.1</WeekdayScheduleFractions>
                      </extension>
                    </BuildingOccupancy>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");

        let occ = specs
            .iter()
            .find(|s| s.name == "Occupancy")
            .expect("Occupancy spec should exist");
        let n_occ = occ
            .parameters
            .get("number_of_occupants")
            .and_then(|v| v.as_f64())
            .expect("number_of_occupants should be present");
        // NumberofBedrooms=3 → derived = 3 + 1 = 4
        assert_eq!(n_occ, 4.0);
    }

    #[test]
    fn occupancy_uses_residents_when_both_fields_present() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingOccupancy>
                      <NumberofResidents>2</NumberofResidents>
                    </BuildingOccupancy>
                    <BuildingConstruction>
                      <NumberofBedrooms>5</NumberofBedrooms>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");

        let occ = specs
            .iter()
            .find(|s| s.name == "Occupancy")
            .expect("Occupancy spec should exist");
        let n_occ = occ
            .parameters
            .get("number_of_occupants")
            .and_then(|v| v.as_f64())
            .expect("number_of_occupants should be present");
        // Both fields present → use NumberofResidents=2 directly, not bedrooms+1=6
        assert_eq!(n_occ, 2.0);
    }

    #[test]
    fn occupancy_entry_with_no_input_errors() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingOccupancy>
                    </BuildingOccupancy>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an occupancy entry that names no input is an error, not a skip");
        let message = err.to_string();
        assert!(
            message.contains("NumberofResidents"),
            "the error must name the missing field, got: {message}"
        );
        assert!(
            message.contains("BuildingOccupancy"),
            "the error must name the element, got: {message}"
        );
    }

    /// Regression: lighting specs must resolve in a deterministic order.
    ///
    /// Lighting groups are aggregated per location before one spec is pushed
    /// per location. That aggregation previously used a `HashMap`, whose
    /// iteration order varies per process/instance (`RandomState`), so the
    /// equipment spec order — and with it output column order and the
    /// float-summation order behind "Total Electric Power" — wobbled between
    /// identical runs. The aggregation now uses a `BTreeMap`, so lighting
    /// specs appear in sorted-location order on every run.
    #[test]
    fn lighting_specs_resolve_in_deterministic_sorted_location_order() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Garages>
                      <Garage>
                        <FloorArea units="ft2">400</FloorArea>
                      </Garage>
                    </Garages>
                    <Foundations>
                      <Foundation>
                        <FoundationType><Basement><Conditioned>true</Conditioned></Basement></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>garage</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <LightingGroup>
                      <Location>interior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <LightingGroup>
                      <Location>exterior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <LightingGroup>
                      <Location>basement</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");

        let resolve_names = || {
            let mut specs = Vec::new();
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect("resolve_scheduled_loads");
            specs
                .into_iter()
                .filter(|s| s.name.ends_with("Lighting"))
                .map(|s| s.name)
                .collect::<Vec<_>>()
        };

        let first = resolve_names();
        assert_eq!(
            first,
            vec![
                "Basement Lighting",
                "Exterior Lighting",
                "Garage Lighting",
                "Indoor Lighting",
            ],
            "lighting specs must appear in sorted-location order"
        );
        // Re-resolving must yield the identical order (run-to-run determinism).
        assert_eq!(first, resolve_names());
    }

    /// Resolves the lighting specs from an XML document and returns them
    /// keyed by name, for lighting-specific assertions.
    fn resolve_lighting_specs(xml: &str) -> Vec<EquipmentSpec> {
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        specs
            .into_iter()
            .filter(|s| s.name.ends_with("Lighting"))
            .collect()
    }

    /// Reads a spec parameter as a `Vec<f64>` (JSON array).
    fn param_f64s(spec: &EquipmentSpec, key: &str) -> Option<Vec<f64>> {
        spec.parameters
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect())
    }

    /// OCHRE hpxml.py `add_simple_schedule_params(extension, prefix)`: HPXML
    /// extension weekday/weekend fractions and month multipliers
    /// (e.g. `InteriorWeekdayScheduleFractions`) take precedence over the
    /// Default Schedule Parameters profiles, selected per location prefix.
    #[test]
    fn lighting_extension_schedule_fractions_prefered_over_defaults() {
        let weekday: String = std::iter::repeat_n("0.04", 24)
            .collect::<Vec<_>>()
            .join(",");
        let weekend: String = std::iter::repeat_n("0.02", 24)
            .collect::<Vec<_>>()
            .join(",");
        let ext_weekday: String = std::iter::repeat_n("0.07", 24)
            .collect::<Vec<_>>()
            .join(",");
        let ext_weekend: String = std::iter::repeat_n("0.03", 24)
            .collect::<Vec<_>>()
            .join(",");
        let months = "1.5,1.5,1.5,1.5,1.5,1.5,1.5,1.5,1.5,1.5,1.5,1.5";
        let ext_months = "0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5";
        let xml = format!(
            r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>interior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <LightingGroup>
                      <Location>exterior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <extension>
                      <InteriorWeekdayScheduleFractions>{weekday}</InteriorWeekdayScheduleFractions>
                      <InteriorWeekendScheduleFractions>{weekend}</InteriorWeekendScheduleFractions>
                      <InteriorMonthlyScheduleMultipliers>{months}</InteriorMonthlyScheduleMultipliers>
                      <ExteriorWeekdayScheduleFractions>{ext_weekday}</ExteriorWeekdayScheduleFractions>
                      <ExteriorWeekendScheduleFractions>{ext_weekend}</ExteriorWeekendScheduleFractions>
                      <ExteriorMonthlyScheduleMultipliers>{ext_months}</ExteriorMonthlyScheduleMultipliers>
                    </extension>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        );
        let specs = resolve_lighting_specs(&xml);

        let indoor = specs
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("Indoor Lighting spec");
        assert_eq!(
            param_f64s(indoor, "weekday_schedule_fractions").as_deref(),
            Some(&[0.04; 24][..]),
            "Indoor Lighting must use InteriorWeekdayScheduleFractions"
        );
        assert_eq!(
            param_f64s(indoor, "weekend_schedule_fractions").as_deref(),
            Some(&[0.02; 24][..]),
            "Indoor Lighting must use InteriorWeekendScheduleFractions"
        );
        assert_eq!(
            param_f64s(indoor, "month_multipliers").as_deref(),
            Some(&[1.5; 12][..]),
            "Indoor Lighting must use InteriorMonthlyScheduleMultipliers"
        );

        let exterior = specs
            .iter()
            .find(|s| s.name == "Exterior Lighting")
            .expect("Exterior Lighting spec");
        assert_eq!(
            param_f64s(exterior, "weekday_schedule_fractions").as_deref(),
            Some(&[0.07; 24][..]),
            "Exterior Lighting must use ExteriorWeekdayScheduleFractions"
        );
        assert_eq!(
            param_f64s(exterior, "weekend_schedule_fractions").as_deref(),
            Some(&[0.03; 24][..]),
            "Exterior Lighting must use ExteriorWeekendScheduleFractions"
        );
        assert_eq!(
            param_f64s(exterior, "month_multipliers").as_deref(),
            Some(&[0.5; 12][..]),
            "Exterior Lighting must use ExteriorMonthlyScheduleMultipliers"
        );
    }

    /// OCHRE gates extension schedule params on the weekday key alone
    /// (`add_simple_schedule_params` returns `{}` without it); a weekend-only
    /// extension must not produce fractions. With only the weekday key, the
    /// weekend param stays absent so the schedule layer falls back to
    /// weekday-equals-weekend, matching OCHRE.
    #[test]
    fn lighting_extension_weekday_only_leaves_weekend_unset() {
        let weekday: String = std::iter::repeat_n("0.04", 24)
            .collect::<Vec<_>>()
            .join(",");
        let xml = format!(
            r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>interior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <extension>
                      <InteriorWeekdayScheduleFractions>{weekday}</InteriorWeekdayScheduleFractions>
                    </extension>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        );
        let specs = resolve_lighting_specs(&xml);
        let indoor = specs
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("Indoor Lighting spec");
        assert_eq!(
            param_f64s(indoor, "weekday_schedule_fractions").as_deref(),
            Some(&[0.04; 24][..])
        );
        assert!(
            !indoor.parameters.contains_key("weekend_schedule_fractions"),
            "weekend fractions must fall back to weekday downstream, not be set here"
        );
    }

    /// Malformed extension fractions (wrong count) must be ignored with a
    /// warning rather than inserted, so the defaults profile is used.
    #[test]
    fn lighting_malformed_extension_fractions_are_ignored() {
        let short = "0.04,0.04,0.04,0.04,0.04,0.04,0.04,0.04,0.04,0.04,0.04,0.04";
        let xml = format!(
            r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>interior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                    <extension>
                      <InteriorWeekdayScheduleFractions>{short}</InteriorWeekdayScheduleFractions>
                    </extension>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        );
        let specs = resolve_lighting_specs(&xml);
        let indoor = specs
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("Indoor Lighting spec");
        assert!(
            !indoor.parameters.contains_key("weekday_schedule_fractions"),
            "12-value fractions must be ignored (expected 24)"
        );
    }

    /// `UsageMultiplier` flows through to `ScheduledLoad` as an unscaled
    /// annual energy plus a `usage_multiplier` parameter (OCHRE parse_lighting
    /// applies it once); it must not be folded into `annual_electric_j`, which
    /// would hide it from `resolved_parameters()` and let an override compound.
    #[test]
    fn lighting_extension_usage_multiplier_flows_through_unscaled() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>interior</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>1000</Value>
                      </Load>
                    </LightingGroup>
                    <extension>
                      <InteriorUsageMultiplier>1.25</InteriorUsageMultiplier>
                    </extension>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let specs = resolve_lighting_specs(xml);
        let indoor = specs
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("Indoor Lighting spec");
        let annual = indoor
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j");
        assert!(
            (annual - 1000.0 * 3.6e6).abs() < 1e-3,
            "the explicit load must stay unscaled, got {annual}"
        );
        assert_eq!(
            indoor
                .parameters
                .get("usage_multiplier")
                .and_then(|v| v.as_f64()),
            Some(1.25),
            "the multiplier must flow through to the scheduled load"
        );

        // The formula-derived path has the same ownership contract. Compare
        // against an independently resolved identity-multiplier document so
        // folding the multiplier into only this branch would fail.
        let derived_xml = xml.replace(
            "<Load>\n                        <Units>kWh/year</Units>\n                        <Value>1000</Value>\n                      </Load>",
            "",
        );
        let derived = resolve_lighting_specs(&derived_xml);
        let derived = derived
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("derived Indoor Lighting spec");
        let baseline = resolve_lighting_specs(&derived_xml.replace("1.25", "1.0"));
        let baseline = baseline
            .iter()
            .find(|s| s.name == "Indoor Lighting")
            .expect("baseline Indoor Lighting spec");
        assert_eq!(param(derived, "usage_multiplier"), Some(1.25));
        assert_eq!(
            param(derived, "annual_electric_j"),
            param(baseline, "annual_electric_j"),
            "derived annual energy must stay unscaled"
        );
    }

    /// OCHRE hpxml.py:1703-1709: garage lighting is only created when a
    /// garage is modeled; HPXML files commonly carry garage lighting groups
    /// for houses without a garage zone.
    #[test]
    fn garage_lighting_skipped_when_no_garage_modeled() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>garage</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let specs = resolve_lighting_specs(xml);
        assert!(
            !specs.iter().any(|s| s.name == "Garage Lighting"),
            "Garage Lighting must not be created when no garage is modeled"
        );
    }

    /// Positive counterpart: a modeled garage (Enclosure/Garages) creates
    /// Garage Lighting.
    #[test]
    fn garage_lighting_created_for_modeled_garage() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Garages>
                      <Garage>
                        <FloorArea units="ft2">400</FloorArea>
                      </Garage>
                    </Garages>
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>garage</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let specs = resolve_lighting_specs(xml);
        assert!(
            specs.iter().any(|s| s.name == "Garage Lighting"),
            "Garage Lighting must be created for a modeled garage"
        );
    }

    /// ResStock-style buildings model the garage through walls with
    /// `InteriorAdjacentTo=garage` (no `Enclosure/Garages` element, so the
    /// auto-created Garage zone has no floor area). A garage referenced by
    /// walls is a modeled garage: OCHRE keeps Garage Lighting for these
    /// buildings (hpxml.py:1703-1709 gates on wall-geometry-derived garage
    /// area, which is positive), so HARES must not skip on missing floor
    /// area alone.
    #[test]
    fn garage_lighting_created_for_garage_referenced_by_walls() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls>
                      <Wall>
                        <SystemIdentifier id='GarageWall'/>
                        <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
                        <InteriorAdjacentTo>garage</InteriorAdjacentTo>
                        <WallType>
                          <WoodStud/>
                        </WallType>
                        <Area>192.0</Area>
                        <Azimuth>135</Azimuth>
                        <Insulation>
                          <SystemIdentifier id='GarageWallInsulation'/>
                          <AssemblyEffectiveRValue>4.0</AssemblyEffectiveRValue>
                        </Insulation>
                      </Wall>
                    </Walls>
                    <Foundations>
                      <Foundation>
                        <FoundationType><SlabOnGrade/></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>garage</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let specs = resolve_lighting_specs(xml);
        assert!(
            specs.iter().any(|s| s.name == "Garage Lighting"),
            "Garage Lighting must be created when walls reference a garage, \
             even without a garage floor area"
        );
    }

    /// Basement lighting must NOT be created when foundation is unconditioned.
    #[test]
    fn basement_lighting_skipped_for_unfinished_basement() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><Basement><Conditioned>false</Conditioned></Basement></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>basement</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        assert!(
            !specs.iter().any(|s| s.name == "Basement Lighting"),
            "Basement Lighting must not be created for Unfinished Basement"
        );
    }

    /// Basement lighting must be created when foundation is conditioned
    /// (Finished Basement).
    #[test]
    fn basement_lighting_created_for_finished_basement() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><Basement><Conditioned>true</Conditioned></Basement></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>basement</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        assert!(
            specs.iter().any(|s| s.name == "Basement Lighting"),
            "Basement Lighting must be created for Finished Basement"
        );
    }

    #[test]
    fn refrigerator_default_energy_is_unscaled_and_multiplier_flows_through() {
        // Refrigerator missing RatedAnnualkWh and AdjustedAnnualkWh, with
        // UsageMultiplier=2.0. Default = 637.0 + 18.0 * n_bedrooms.
        // With 3 bedrooms: default = 691.0, left unscaled; the multiplier
        // flows through to `ScheduledLoad`, which applies it once at step
        // time instead of compounding it here.
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                  <Appliances>
                    <Refrigerator>
                      <extension>
                        <UsageMultiplier>2.0</UsageMultiplier>
                      </extension>
                    </Refrigerator>
                  </Appliances>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");

        let fridge = specs
            .iter()
            .find(|s| s.name == "Refrigerator")
            .expect("Refrigerator spec should exist");
        let annual_j = fridge
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j should be present");
        // Default for 3 bedrooms: 637.0 + 18.0 * 3.0 = 691.0 (in joules,
        // unscaled).
        assert!(
            (annual_j - 691.0 * 3.6e6).abs() < 100.0,
            "expected ~691.0 kWh in joules unscaled, got {annual_j}"
        );
        assert_eq!(
            fridge
                .parameters
                .get("usage_multiplier")
                .and_then(|v| v.as_f64()),
            Some(2.0),
            "the multiplier must flow through to the scheduled load"
        );
    }

    #[test]
    fn freezer_default_energy_is_unscaled_and_multiplier_flows_through() {
        // Freezer missing RatedAnnualkWh and AdjustedAnnualkWh, with
        // UsageMultiplier=1.5. Default = 319.8, left unscaled; the
        // multiplier flows through to `ScheduledLoad`.
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                  <Appliances>
                    <Freezer>
                      <extension>
                        <UsageMultiplier>1.5</UsageMultiplier>
                      </extension>
                    </Freezer>
                  </Appliances>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");

        let freezer = specs
            .iter()
            .find(|s| s.name == "Freezer")
            .expect("Freezer spec should exist");
        let annual_j = freezer
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j should be present");
        // Default = 319.8 (in joules, unscaled).
        assert!(
            (annual_j - 319.8 * 3.6e6).abs() < 100.0,
            "expected ~319.8 kWh in joules unscaled, got {annual_j}"
        );
        assert_eq!(
            freezer
                .parameters
                .get("usage_multiplier")
                .and_then(|v| v.as_f64()),
            Some(1.5),
            "the multiplier must flow through to the scheduled load"
        );
    }

    #[test]
    fn appliance_usage_multiplier_scales_once_at_the_owning_layer() {
        // Run two identical HPXML buildings, one with UsageMultiplier=2.0
        // and one with UsageMultiplier=1.0 (baseline). The non-scheduled
        // appliances resolve their annual energy doubled; Refrigerator and
        // Freezer stay unscaled and carry the multiplier through to
        // `ScheduledLoad`.
        let building_xml = |multiplier: f64| -> String {
            format!(
                r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                  <Appliances>
                    <ClothesWasher>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </ClothesWasher>
                    <ClothesDryer>
                      <FuelType>electricity</FuelType>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </ClothesDryer>
                    <Dishwasher>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </Dishwasher>
                    <Refrigerator>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </Refrigerator>
                    <Freezer>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </Freezer>
                    <CookingRange>
                      <FuelType>electricity</FuelType>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </CookingRange>
                    <Microwave>
                      <extension>
                        <UsageMultiplier>{multiplier}</UsageMultiplier>
                      </extension>
                    </Microwave>
                  </Appliances>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
            )
        };

        let resolve = |xml: &str| -> BTreeMap<String, (f64, Option<f64>)> {
            let building = parse_building(xml).expect("building should parse");
            let mut specs = Vec::new();
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect("resolve_scheduled_loads");
            specs
                .into_iter()
                .filter_map(|s| {
                    s.parameters
                        .get("annual_electric_j")
                        .and_then(|v| v.as_f64())
                        .map(|kwh| {
                            let multiplier = s
                                .parameters
                                .get("usage_multiplier")
                                .and_then(|v| v.as_f64());
                            (s.name, (kwh, multiplier))
                        })
                })
                .collect()
        };

        let baseline_xml = building_xml(1.0);
        let doubled_xml = building_xml(2.0);

        let baseline = resolve(&baseline_xml);
        let doubled = resolve(&doubled_xml);

        // The non-scheduled appliances apply the multiplier in the
        // resolver, so their resolved annual energy doubles and no dead
        // `usage_multiplier` key survives on the spec.
        for name in [
            "Clothes Washer",
            "Clothes Dryer",
            "Dishwasher",
            "Cooking Range",
            "Microwave",
        ] {
            let (base_j, _) = baseline
                .get(name)
                .unwrap_or_else(|| panic!("{name} missing from baseline"));
            let (dbl_j, dbl_mult) = doubled
                .get(name)
                .unwrap_or_else(|| panic!("{name} missing from doubled run"));
            assert!(
                (dbl_j - base_j * 2.0).abs() < 0.1,
                "{name}: baseline={base_j}, doubled={dbl_j}, expected 2x"
            );
            assert_eq!(
                *dbl_mult, None,
                "{name}: the multiplier is folded in, not a spec key"
            );
        }
        // Refrigerator and Freezer stay unscaled in the resolver: the
        // multiplier flows through to `ScheduledLoad`, which applies it once
        // at step time, so their resolved annual energy is identical and the
        // spec carries the multiplier.
        for name in ["Refrigerator", "Freezer"] {
            let (base_j, _) = baseline
                .get(name)
                .unwrap_or_else(|| panic!("{name} missing from baseline"));
            let (dbl_j, dbl_mult) = doubled
                .get(name)
                .unwrap_or_else(|| panic!("{name} missing from doubled run"));
            assert!(
                (dbl_j - base_j).abs() < 0.1,
                "{name}: annual energy must stay unscaled, baseline={base_j}, doubled={dbl_j}"
            );
            assert_eq!(
                *dbl_mult,
                Some(2.0),
                "{name}: the doubled run must carry usage_multiplier=2.0"
            );
        }
    }

    /// Basement lighting must NOT be created when no foundation type
    /// is specified (slab-on-grade default: foundation_name = None).
    #[test]
    fn basement_lighting_skipped_when_no_foundation() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
                   xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls /></Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>basement</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                    </LightingGroup>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        assert!(
            !specs.iter().any(|s| s.name == "Basement Lighting"),
            "Basement Lighting must not be created when no foundation type is specified"
        );
    }

    /// A malformed building-metadata numeric leaf fails the load resolve with
    /// a `Parse` naming the element and raw text, rather than reading as
    /// absent and substituting a default count.
    #[test]
    fn malformed_building_metadata_numeric_fails_closed() {
        for (bedrooms, residents, element, raw) in [
            ("three", None, "NumberofBedrooms", "three"),
            ("3", Some("many"), "NumberofResidents", "many"),
        ] {
            let occupancy = residents
                .map(|r| {
                    format!(
                        "<BuildingOccupancy><NumberofResidents>{r}</NumberofResidents>\
                         </BuildingOccupancy>"
                    )
                })
                .unwrap_or_default();
            let details = format!(
                "<BuildingDetails><BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>{bedrooms}</NumberofBedrooms>\
                 </BuildingConstruction>{occupancy}</BuildingSummary>\
                 <Appliances><Freezer/></Appliances></BuildingDetails>"
            );
            let building = building_with_details(&details, vec![conditioned_zone()]);
            let mut specs = Vec::new();
            let err = resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect_err("a malformed metadata leaf must fail closed");
            let message = err.to_string();
            assert!(
                message.contains(element) && message.contains(raw),
                "the error must name {element} and {raw}, got: {message}"
            );
        }
    }

    /// A malformed `CeilingFan/Airflow/Efficiency` fails the resolve with a
    /// `Parse` naming the element and raw text, rather than defaulting to the
    /// 3000/42.6 W-per-CFM convention.
    #[test]
    fn malformed_ceiling_fan_efficiency_fails_closed() {
        let details = "<BuildingDetails>\
             <BuildingSummary><BuildingConstruction>\
             <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
             <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/><Count>1</Count>\
             <Airflow><Efficiency>abc</Efficiency></Airflow>\
             </CeilingFan></Lighting></BuildingDetails>";
        let building = building_with_details(details, vec![conditioned_zone()]);
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("a malformed ceiling fan efficiency must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("Efficiency") && message.contains("abc"),
            "the error must name the element and raw text, got: {message}"
        );
    }

    fn dehumidifier_test_building(zones: Vec<Zone>) -> Building {
        appliance_test_building(
            r#"<Dehumidifier>
                 <SystemIdentifier id="Dehumidifier1"/>
                 <Capacity>70</Capacity>
               </Dehumidifier>"#,
            zones,
        )
    }

    fn appliance_test_building(appliances: &str, zones: Vec<Zone>) -> Building {
        let details = parse_xml_document(&format!(
            "<BuildingDetails>\
             <BuildingSummary><BuildingConstruction>\
             <NumberofBedrooms>3</NumberofBedrooms>\
             </BuildingConstruction></BuildingSummary>\
             <Appliances>{appliances}</Appliances></BuildingDetails>"
        ))
        .expect("parse appliance details");
        Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones,
            boundaries: vec![],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            unavailable_periods: Vec::new(),
            details_xml: details,
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: crate::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    fn dehumidifier_zone_id_from_spec(spec: &EquipmentSpec) -> Option<u16> {
        spec.typed_config
            .as_ref()
            .expect("dehumidifier spec carries a typed config")
            .typed::<DehumidifierConfig>()
            .expect("typed config deserializes to DehumidifierConfig")
            .zone_id
    }

    #[test]
    fn dehumidifier_zone_id_resolves_to_conditioned_zone_not_first_zone() {
        let building = dehumidifier_test_building(vec![foundation_zone(), conditioned_zone()]);
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        let spec = specs
            .iter()
            .find(|s| s.name == DEHUMIDIFIER.name)
            .expect("dehumidifier spec resolved");
        assert_eq!(
            dehumidifier_zone_id_from_spec(spec),
            Some(2),
            "the dehumidifier must be wired to the conditioned zone's id, not the first zone"
        );
    }

    #[test]
    fn dehumidifier_errors_when_no_conditioned_zone_exists() {
        let building = dehumidifier_test_building(vec![foundation_zone()]);
        let mut specs = Vec::new();
        let result = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        );
        let err = result.expect_err(
            "a dehumidifier in a building with no conditioned zone must fail resolution",
        );
        assert!(
            matches!(err, HpxmlError::NoConditionedZone { ref equipment } if equipment == "Dehumidifier"),
            "expected NoConditionedZone naming the dehumidifier, got: {err:?}"
        );
        assert!(
            specs.iter().all(|s| s.name != "Dehumidifier"),
            "the rejected dehumidifier spec must not be pushed"
        );
    }

    fn occupancy_test_building(summary: &str, appliances: &str, zones: Vec<Zone>) -> Building {
        let details = parse_xml_document(&format!(
            "<BuildingDetails>{summary}<Appliances>{appliances}</Appliances></BuildingDetails>"
        ))
        .expect("parse occupancy details");
        let mut building = appliance_test_building("", zones);
        building.details_xml = details;
        building
    }

    /// OCHRE hpxml.py:791-800: with occupants present every appliance energy
    /// formula takes the occupant-adjusted bedroom count, and the raw
    /// `NumberofBedrooms` plays no part. For 3 occupants in a detached home
    /// the adjusted count is -1.47 + 1.69*3 = 3.6 whether the HPXML says 3
    /// bedrooms or 5.
    #[test]
    fn appliance_energies_use_the_occupant_adjusted_bedroom_count() {
        let summary = "<BuildingSummary>\
             <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms>\
             <ResidentialFacilityType>single-family detached</ResidentialFacilityType>\
             </BuildingConstruction>\
             <BuildingOccupancy><NumberofResidents>3</NumberofResidents></BuildingOccupancy>\
           </BuildingSummary>";
        let building = occupancy_test_building(
            summary,
            r"<Dishwasher/><CookingRange/><Refrigerator/>",
            vec![conditioned_zone()],
        );
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("appliances resolve");
        let specs = specs;
        let find = |name: &str| specs.iter().find(|s| s.name == name).expect(name);

        // Dishwasher: kwh_per_cycle = ((33.12*0.5497/1.09 - 467*0.02504)
        //   / (0.12*0.5497/1.09 - 0.02504)) / (4*52) with the label defaults;
        // the cycles rule is OpenStudio-HPXML's operational form
        // (scy = 91 + 30*n_occ = 181 at 3 residents), not the bedroom count.
        let kwh_per_cyc = ((33.12 * 0.5497 / 1.09 - 467.0 * 0.12 * 0.02504 / 0.12)
            / (0.12 * 0.5497 / 1.09 - 0.02504))
            / (4.0 * 52.0);
        let expected = kwh_per_cyc * (91.0 + 30.0 * 3.0) * 3.6e6;
        let actual =
            param(find("Dishwasher"), "annual_electric_j").expect("dishwasher annual energy");
        assert!(
            (actual - expected).abs() < 1e-3,
            "dishwasher annual energy {actual} != resident-cycles {expected}"
        );

        // Cooking range (electric): 331 + 39*n_bedrooms at 3.6, the
        // OCHRE-adjusted count the range's own formula keeps, in joules.
        let expected_range = (331.0 + 39.0 * 3.6) * 3.6e6;
        let actual_range =
            param(find("Cooking Range"), "annual_electric_j").expect("range annual energy");
        assert!(
            (actual_range - expected_range).abs() < 1e-3,
            "range annual energy {actual_range} != adjusted-count {expected_range}"
        );

        // Refrigerator default: 637 + 18*n_bedrooms at 3.6, held in joules.
        let expected_fridge = (637.0 + 18.0 * 3.6) * 3.6e6;
        let actual_fridge =
            param(find("Refrigerator"), "annual_electric_j").expect("fridge annual energy");
        assert!(
            (actual_fridge - expected_fridge).abs() < 1e-3,
            "refrigerator default {actual_fridge} != adjusted-count {expected_fridge}"
        );
    }

    /// Attached homes and apartment units take the -0.68 + 1.09*occupants
    /// branch (OCHRE hpxml.py:796-797).
    #[test]
    fn attached_homes_take_the_attached_bedroom_adjustment() {
        let summary = "<BuildingSummary>\
             <BuildingConstruction><NumberofBedrooms>4</NumberofBedrooms>\
             <ResidentialFacilityType>single-family attached</ResidentialFacilityType>\
             </BuildingConstruction>\
             <BuildingOccupancy><NumberofResidents>3</NumberofResidents></BuildingOccupancy>\
           </BuildingSummary>";
        let building =
            occupancy_test_building(summary, r"<CookingRange/>", vec![conditioned_zone()]);
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("appliances resolve");
        let range = specs
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("range");
        let expected = (331.0 + 39.0 * (-0.68 + 1.09 * 3.0)) * 3.6e6;
        let actual = param(range, "annual_electric_j").expect("range annual energy");
        assert!(
            (actual - expected).abs() < 1e-3,
            "range annual energy {actual} != attached adjustment {expected}"
        );
    }

    /// Without occupants OCHRE cannot apply the adjustment, so the raw
    /// `NumberofBedrooms` stands.
    #[test]
    fn appliance_energies_keep_the_raw_bedroom_count_without_occupants() {
        let summary = "<BuildingSummary>\
             <BuildingConstruction><NumberofBedrooms>5</NumberofBedrooms>\
             <ResidentialFacilityType>single-family detached</ResidentialFacilityType>\
             </BuildingConstruction>\
           </BuildingSummary>";
        let building =
            occupancy_test_building(summary, "<CookingRange/>", vec![conditioned_zone()]);
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("appliances resolve");
        let range = specs
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("range");
        assert_eq!(
            param(range, "annual_electric_j"),
            Some((331.0 + 39.0 * 5.0) * 3.6e6)
        );
    }

    #[test]
    fn adjusted_bedroom_count_follows_ochre_formulas() {
        use super::adjusted_bedroom_count as adj;
        let detached = Some("single-family detached");
        let attached = Some("single-family attached");
        let manufactured = Some("manufactured home");
        let apartment = Some("apartment unit");
        let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-12, "{a} != {b}");
        close(adj(Some(3.0), detached, 3.0), -1.47 + 1.69 * 3.0);
        close(adj(Some(3.0), manufactured, 3.0), -1.47 + 1.69 * 3.0);
        close(adj(Some(3.0), attached, 3.0), -0.68 + 1.09 * 3.0);
        close(adj(Some(3.0), apartment, 3.0), -0.68 + 1.09 * 3.0);
        // max(0, .) floors the detached formula at zero occupants.
        assert_eq!(adj(Some(0.5), detached, 3.0), 0.0);
        // An unrecognized house type label falls back to the detached branch.
        close(adj(Some(3.0), Some("sro"), 3.0), -1.47 + 1.69 * 3.0);
        // No occupants: the raw count stands.
        assert_eq!(adj(None, detached, 3.0), 3.0);
    }

    /// A building whose `details_xml` is exactly the given fragment, with
    /// the appliance test's zones: the seam for the load kinds that live
    /// outside `<Appliances>` (miscellaneous loads, lighting, occupancy).
    fn building_with_details(details_xml: &str, zones: Vec<Zone>) -> Building {
        let details = parse_xml_document(details_xml).expect("parse details");
        let mut building = appliance_test_building("", zones);
        building.details_xml = details;
        building
    }

    /// Resolve a `<BuildingDetails>` fragment and return the specs together
    /// with the structured warnings the resolve produced.
    fn resolve_details_with_warnings(
        details_xml: &str,
        zones: Vec<Zone>,
    ) -> (Vec<EquipmentSpec>, Vec<Warning>) {
        let building = building_with_details(details_xml, zones);
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut warnings,
        )
        .expect("the scheduled loads must resolve");
        (specs, warnings)
    }

    /// Every appliance whose energy arrives from an explicit element or its
    /// own standard formula resolves silently. The unresolved-energy diagnostic
    /// runs only after both energy-resolution stages.
    #[test]
    fn explicit_and_formula_derived_appliances_emit_no_warning() {
        let cases: &[(&str, &str)] = &[
            (
                "range with rated energy",
                "<CookingRange><RatedAnnualkWh>200</RatedAnnualkWh></CookingRange>",
            ),
            (
                "range with annual load",
                "<CookingRange><Load><Units>kWh/year</Units><Value>200</Value></Load></CookingRange>",
            ),
            ("range from formula", "<CookingRange/>"),
            (
                "dryer with rated energy",
                "<ClothesDryer><RatedAnnualkWh>600</RatedAnnualkWh></ClothesDryer>",
            ),
            (
                "dryer with annual load",
                "<ClothesDryer><Load><Units>kWh/year</Units><Value>600</Value></Load></ClothesDryer>",
            ),
            ("dryer from formula", "<ClothesDryer/>"),
            (
                "microwave with rated energy",
                "<Microwave><RatedAnnualkWh>150</RatedAnnualkWh></Microwave>",
            ),
            (
                "microwave with annual load",
                "<Microwave><Load><Units>kWh/year</Units><Value>150</Value></Load></Microwave>",
            ),
            ("microwave from formula", "<Microwave/>"),
            (
                "gas range with annual fuel load (therm)",
                "<CookingRange><FuelType>natural gas</FuelType>\
                 <Load><Units>therm/year</Units><Value>30</Value></Load></CookingRange>",
            ),
            (
                "gas range with annual fuel load (Btuh)",
                "<CookingRange><FuelType>natural gas</FuelType>\
                 <Load><Units>Btuh</Units><Value>100000</Value></Load></CookingRange>",
            ),
            (
                "gas dryer with annual fuel load (therm)",
                "<ClothesDryer><FuelType>natural gas</FuelType>\
                 <Load><Units>therm/year</Units><Value>30</Value></Load></ClothesDryer>",
            ),
            (
                "washer with annual electric load",
                "<ClothesWasher><Load><Units>kWh/year</Units><Value>400</Value></Load></ClothesWasher>",
            ),
            (
                "washer with annual fuel load",
                "<ClothesWasher><Load><Units>therm/year</Units><Value>30</Value></Load></ClothesWasher>",
            ),
            (
                "dishwasher with annual electric load",
                "<Dishwasher><Load><Units>kWh/year</Units><Value>400</Value></Load></Dishwasher>",
            ),
            (
                "dishwasher with annual fuel load",
                "<Dishwasher><Load><Units>therm/year</Units><Value>30</Value></Load></Dishwasher>",
            ),
        ];
        for (case, appliance) in cases {
            let mut specs = Vec::new();
            let mut warnings = Vec::new();
            let log = captured_warnings(|| {
                let building = building_with_details(
                    &format!(
                        "<BuildingDetails>\
                         <BuildingSummary><BuildingConstruction>\
                         <NumberofBedrooms>3</NumberofBedrooms>\
                         </BuildingConstruction></BuildingSummary>\
                         <Appliances>{appliance}</Appliances></BuildingDetails>"
                    ),
                    vec![conditioned_zone()],
                );
                resolve_scheduled_loads(
                    &building,
                    &DefaultsStore::empty(),
                    &mut specs,
                    &mut warnings,
                )
                .expect("the appliance must resolve");
            });
            assert!(
                !specs.is_empty(),
                "{case}: the appliance must still resolve to a spec"
            );
            assert!(
                warnings.is_empty(),
                "{case}: an explicit or formula-derived appliance must not emit a structured warning, got {warnings:?}"
            );
            assert!(
                log.is_empty(),
                "{case}: a valid appliance must not log a warning, got:\n{log}"
            );
        }
    }

    #[test]
    fn wet_appliance_unqualified_annual_load_remains_explicit_energy() {
        for (name, element) in [
            ("Clothes Washer", "ClothesWasher"),
            ("Dishwasher", "Dishwasher"),
        ] {
            let (specs, warnings) = resolve_details_with_warnings(
                &format!(
                    "<BuildingDetails>\
                     <BuildingSummary><BuildingConstruction>\
                     <NumberofBedrooms>3</NumberofBedrooms>\
                     </BuildingConstruction></BuildingSummary>\
                     <Appliances><{element}>\
                     <Load><Value>400</Value></Load>\
                     </{element}></Appliances></BuildingDetails>"
                ),
                vec![conditioned_zone()],
            );
            let spec = specs.iter().find(|s| s.name == *name).expect(name);
            assert_eq!(param(spec, "annual_electric_j"), Some(400.0 * 3.6e6));
            assert!(warnings.is_empty(), "{name}: got {warnings:?}");
        }
    }

    /// An explicit electric annual Load remains subject to the appliance's
    /// UsageMultiplier, just like the formula-derived energy.
    #[test]
    fn wet_appliance_annual_load_respects_usage_multiplier() {
        for (name, element) in [
            ("Clothes Washer", "ClothesWasher"),
            ("Dishwasher", "Dishwasher"),
        ] {
            for units in ["<Units>kWh/year</Units>", ""] {
                let (specs, warnings) = resolve_details_with_warnings(
                    &format!(
                        "<BuildingDetails>\
                         <BuildingSummary><BuildingConstruction>\
                         <NumberofBedrooms>3</NumberofBedrooms>\
                         </BuildingConstruction></BuildingSummary>\
                         <Appliances><{element}>\
                         <Load>{units}<Value>400</Value></Load>\
                         <extension><UsageMultiplier>2</UsageMultiplier></extension>\
                         </{element}></Appliances></BuildingDetails>"
                    ),
                    vec![conditioned_zone()],
                );
                let spec = specs.iter().find(|s| s.name == *name).expect(name);
                assert_eq!(
                    param(spec, "annual_electric_j"),
                    Some(800.0 * 3.6e6),
                    "{name}: the explicit annual energy must take the usage multiplier"
                );
                assert!(warnings.is_empty(), "{name}: got {warnings:?}");
            }
        }
    }

    /// A home with zero residents has no wet-appliance energy, including
    /// when the appliance declares an explicit annual Load.
    #[test]
    fn wet_appliance_annual_load_is_zero_without_residents() {
        for (name, element) in [
            ("Clothes Washer", "ClothesWasher"),
            ("Dishwasher", "Dishwasher"),
        ] {
            for units in ["<Units>kWh/year</Units>", ""] {
                let (specs, warnings) = resolve_details_with_warnings(
                    &format!(
                        "<BuildingDetails>\
                         <BuildingSummary>\
                         <BuildingOccupancy><NumberofResidents>0</NumberofResidents></BuildingOccupancy>\
                         <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>\
                         </BuildingSummary>\
                         <Appliances><{element}>\
                         <Load>{units}<Value>400</Value></Load>\
                         </{element}></Appliances></BuildingDetails>"
                    ),
                    vec![conditioned_zone()],
                );
                let spec = specs.iter().find(|s| s.name == *name).expect(name);
                assert_eq!(
                    param(spec, "annual_electric_j"),
                    Some(0.0),
                    "{name}: zero residents must zero an explicit annual load too"
                );
                assert!(warnings.is_empty(), "{name}: got {warnings:?}");
            }
        }
    }

    /// A fuel annual `Load` on an appliance lands in `annual_gas_j` (not
    /// `annual_electric_j`), proving the carrier dispatch is wired to the
    /// right key and not merely silent.
    #[test]
    fn annual_fuel_load_appliances_use_the_gas_energy_key() {
        let cases: &[(&str, &str, &str)] = &[
            ("Cooking Range", "CookingRange", "therm/year"),
            ("Cooking Range", "CookingRange", "Btuh"),
            ("Clothes Dryer", "ClothesDryer", "therm/year"),
        ];
        for (name, element, units) in cases {
            let (specs, warnings) = resolve_details_with_warnings(
                &format!(
                    "<BuildingDetails>\
                     <BuildingSummary><BuildingConstruction>\
                     <NumberofBedrooms>3</NumberofBedrooms>\
                     </BuildingConstruction></BuildingSummary>\
                     <Appliances><{element}><FuelType>natural gas</FuelType>\
                     <Load><Units>{units}</Units><Value>30</Value></Load>\
                     </{element}></Appliances></BuildingDetails>"
                ),
                vec![conditioned_zone()],
            );
            let spec = specs.iter().find(|s| s.name == *name).expect(name);
            assert!(param(spec, "annual_gas_j").is_some(), "{name} {units}");
            assert!(
                param(spec, "annual_electric_j").is_none(),
                "{name} {units}: a fuel load must not land in the electric key"
            );
            assert!(warnings.is_empty(), "{name} {units}: got {warnings:?}");
        }
    }

    /// A genuinely unknown annual `Load` unit is not a supported carrier:
    /// the dispatcher warns once and the appliance still falls through to
    /// its own formula, so only the unit warning is emitted.
    #[test]
    fn unknown_annual_load_unit_still_warns() {
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            let building = building_with_details(
                "<BuildingDetails>\
                 <BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms>\
                 </BuildingConstruction></BuildingSummary>\
                 <Appliances><CookingRange>\
                 <Load><Units>gigajoules</Units><Value>30</Value></Load>\
                 </CookingRange></Appliances></BuildingDetails>",
                vec![conditioned_zone()],
            );
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the appliance must still resolve");
        });
        let range = specs
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("Cooking Range spec");
        assert!(
            param(range, "annual_electric_j").is_some(),
            "the formula must still supply the energy"
        );
        assert!(warnings.is_empty(), "got {warnings:?}");
        assert_eq!(
            log.matches("Unrecognized annual load energy unit").count(),
            1,
            "a genuinely unknown unit warns exactly once, got:\n{log}"
        );
    }

    /// The dehumidifier resolves silently: it carries no gain-fraction
    /// parameters and computes its own sensible and latent gains, so the
    /// unregistered-equipment diagnostic does not apply.
    #[test]
    fn dehumidifier_emits_no_warning() {
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            let building = building_with_details(
                "<BuildingDetails>\
                 <BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms>\
                 </BuildingConstruction></BuildingSummary>\
                 <Appliances><Dehumidifier><Capacity>70</Capacity></Dehumidifier></Appliances>\
                 </BuildingDetails>",
                vec![conditioned_zone()],
            );
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the dehumidifier must resolve");
        });
        assert!(specs.iter().any(|s| s.name == "Dehumidifier"));
        assert!(warnings.is_empty(), "got {warnings:?}");
        assert!(
            log.is_empty(),
            "the dehumidifier models its own gains, got:\n{log}"
        );
    }

    /// `n_bedrooms + 1` is the standard ANSI/RESNET derivation for an input
    /// that omits `NumberofResidents`, so it logs at DEBUG without warning.
    #[test]
    fn bedroom_derived_occupancy_emits_no_warning() {
        let occupancy = "<BuildingOccupancy><extension>\
            <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.4,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.4,0.4,0.2,0.1</WeekdayScheduleFractions>\
            </extension></BuildingOccupancy>";
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_debug(|| {
            let building = building_with_details(
                &format!(
                    "<BuildingDetails><BuildingSummary>{occupancy}\
                     <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>\
                     </BuildingSummary></BuildingDetails>"
                ),
                vec![conditioned_zone()],
            );
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("occupancy resolves");
        });
        let occ = specs
            .iter()
            .find(|s| s.name == "Occupancy")
            .expect("Occupancy spec");
        assert_eq!(param(occ, "number_of_occupants"), Some(4.0));
        assert!(
            warnings.is_empty(),
            "the bedroom-derived occupant count is routine, got {warnings:?}"
        );
        assert!(
            log.contains("DEBUG") && log.contains("derived occupant count"),
            "the standard derivation must remain observable at DEBUG, got:\n{log}"
        );
        assert!(
            !log.contains(" WARN ") && !log.contains(" ERROR "),
            "the bedroom-derived occupant count and the Occupancy gain lookup are routine, got:\n{log}"
        );
    }

    /// With neither `NumberofResidents` nor `NumberofBedrooms` the resolver
    /// falls back to the hardcoded three occupants, and that substitution is
    /// surfaced as a structured warning rather than a tracing line alone.
    #[test]
    fn occupancy_without_residents_or_bedrooms_warns_about_the_three_occupant_default() {
        let occupancy = "<BuildingOccupancy><extension>\
            <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.4,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.6,0.4,0.4,0.2,0.1</WeekdayScheduleFractions>\
            </extension></BuildingOccupancy>";
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            (specs, warnings) = resolve_details_with_warnings(
                &format!(
                    "<BuildingDetails><BuildingSummary>{occupancy}</BuildingSummary></BuildingDetails>"
                ),
                vec![conditioned_zone()],
            );
        });
        let occ = specs
            .iter()
            .find(|s| s.name == "Occupancy")
            .expect("Occupancy spec");
        assert_eq!(param(occ, "number_of_occupants"), Some(3.0));
        assert_eq!(warnings.len(), 1, "got {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "hpxml");
        assert!(
            warnings[0].message.contains("3 occupants"),
            "the warning must name the default, got: {}",
            warnings[0].message
        );
        assert!(
            log.contains(" WARN ") && log.contains("defaulting to 3 occupants"),
            "the recoverable fallback must log at WARN, got:\n{log}"
        );
        assert!(
            !log.contains(" ERROR "),
            "construction continues, so the fallback must not log at ERROR, got:\n{log}"
        );
    }

    /// An unrecognized `PlugLoadType` is a genuine fallback to MELs and
    /// carries a structured warning; the enumeration's own `other` value is
    /// recognized and silent.
    #[test]
    fn unrecognized_plug_load_type_warns_and_falls_back_to_mels() {
        let (specs, warnings) = resolve_details_with_warnings(
            "<BuildingDetails><MiscLoads><PlugLoad>\
             <PlugLoadType>gaming console</PlugLoadType></PlugLoad></MiscLoads></BuildingDetails>",
            vec![conditioned_zone()],
        );
        assert!(specs.iter().any(|s| s.name == "MELs"));
        assert_eq!(warnings.len(), 1, "got {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "hpxml");
        assert!(
            warnings[0].message.contains("gaming console"),
            "the warning must name the value, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn plug_load_type_other_is_recognized_and_silent() {
        let (specs, warnings) = resolve_details_with_warnings(
            "<BuildingDetails><MiscLoads><PlugLoad>\
             <PlugLoadType>other</PlugLoadType></PlugLoad></MiscLoads></BuildingDetails>",
            vec![conditioned_zone()],
        );
        assert!(specs.iter().any(|s| s.name == "MELs"));
        assert!(warnings.is_empty(), "got {warnings:?}");
    }

    /// Unsupported `FuelLoadType` values (including the HPXML catch-all `other`,
    /// unrecognized names, and blank elements) fail closed with `InvalidField`
    /// naming the path, system kind, and received value.
    #[test]
    fn unsupported_fuel_load_type_is_rejected() {
        for value in ["other", "charcoal", ""] {
            let details = format!(
                "<BuildingDetails><MiscLoads><FuelLoad>\
                 <SystemIdentifier id=\"fuel1\"/>\
                 <FuelLoadType>{value}</FuelLoadType>\
                 </FuelLoad></MiscLoads></BuildingDetails>"
            );
            let building = building_with_details(&details, vec![conditioned_zone()]);
            let err = resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .expect_err("an unsupported FuelLoadType must fail closed");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path: "MiscLoads/FuelLoad/FuelLoadType",
                        system_kind: "Fuel Load",
                        system_id: ref id,
                        value_received: ref received,
                        ..
                    } if id == "fuel1" && received == value
                ),
                "expected InvalidField for FuelLoadType `{value}`, got {err:?}"
            );
        }
    }

    /// A `FuelLoad` omitting `<FuelLoadType>` fails closed with `MissingField`.
    #[test]
    fn missing_fuel_load_type_is_rejected() {
        let building = building_with_details(
            "<BuildingDetails><MiscLoads><FuelLoad>\
             <SystemIdentifier id=\"fuel1\"/>\
             </FuelLoad></MiscLoads></BuildingDetails>",
            vec![conditioned_zone()],
        );
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("a FuelLoad without FuelLoadType must fail closed");
        assert!(
            matches!(
                err,
                HpxmlError::MissingField {
                    path: "MiscLoads/FuelLoad/FuelLoadType",
                    system_kind: "Fuel Load",
                    system_id: ref id,
                    ..
                } if id == "fuel1"
            ),
            "expected MissingField for absent FuelLoadType, got {err:?}"
        );
    }

    /// Interior and exterior lighting take the indoor floor area without a
    /// warning. The location was validated above, so the fallback is unreachable.
    #[test]
    fn interior_and_exterior_lighting_emit_no_warning() {
        let mut zone = conditioned_zone();
        zone.floor_area_m2 = Some(100.0);
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            let building = building_with_details(
                "<BuildingDetails><Lighting>\
                 <LightingGroup><Location>interior</Location>\
                 <LightingType><LightEmittingDiode/></LightingType>\
                 <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation></LightingGroup>\
                 <LightingGroup><Location>exterior</Location>\
                 <LightingType><LightEmittingDiode/></LightingType>\
                 <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation></LightingGroup>\
                 </Lighting></BuildingDetails>",
                vec![zone],
            );
            resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("lighting resolves");
        });
        assert!(specs.iter().any(|s| s.name == "Indoor Lighting"));
        assert!(specs.iter().any(|s| s.name == "Exterior Lighting"));
        assert!(warnings.is_empty(), "got {warnings:?}");
        assert!(
            log.is_empty(),
            "interior and exterior lighting are recognized locations, got:\n{log}"
        );
    }

    /// Resolve ventilation fans from a `BuildingDetails` fragment and return
    /// the specs, structured warnings, and WARN-level trace it produced.
    fn resolve_ventilation_with_warnings(fans: &str) -> (Vec<EquipmentSpec>, Vec<Warning>, String) {
        let details = parse_xml_document(&format!(
            "<BuildingDetails><Systems><MechanicalVentilation><VentilationFans>\
             {fans}</VentilationFans></MechanicalVentilation></Systems></BuildingDetails>"
        ))
        .expect("parse ventilation details");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let building = building_with_details("<BuildingDetails/>", vec![conditioned_zone()]);
        let log = captured_warnings(|| {
            resolve_ventilation(
                &building,
                &details,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the ventilation fans must resolve");
        });
        (specs, warnings, log)
    }

    /// HPXML supply-only and central-fan-integrated-supply fans must flow
    /// through the production resolver into a coreless supply-fan unit whose
    /// step publishes supply-side fan power and zero exhaust power.
    #[test]
    fn supply_only_and_cfis_fans_initialize_and_step_as_supply_fans() {
        use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
        use hares_equipment::Equipment;
        use hares_equipment::ventilation::Ventilation;
        use hares_types::{
            EnvironmentState, GridState, PortSlots, WeatherState, ZoneId, ZoneState, telemetry_keys,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.003,
                pressure_kpa: 101.325,
                ..WeatherState::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid time"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };

        for fan_type in ["supply only", "central fan integrated supply"] {
            let building = building_with_details(
                &format!(
                    "<BuildingDetails>\
                     <BuildingSummary><BuildingConstruction>\
                     <NumberofBedrooms>3</NumberofBedrooms>\
                     </BuildingConstruction></BuildingSummary>\
                     <Systems><MechanicalVentilation><VentilationFans>\
                     <VentilationFan>\
                     <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
                     <FanType>{fan_type}</FanType><RatedFlowRate>50</RatedFlowRate>\
                     <FanPower>40</FanPower>\
                     </VentilationFan></VentilationFans></MechanicalVentilation></Systems>\
                     </BuildingDetails>"
                ),
                vec![conditioned_zone()],
            );
            let mut warnings = Vec::new();
            let specs = crate::hpxml::equipment::resolve_equipment(
                &building,
                None,
                None,
                &DefaultsStore::empty(),
                None,
                &mut warnings,
            )
            .unwrap_or_else(|err| panic!("{fan_type}: resolve_equipment failed: {err}"));
            assert!(warnings.is_empty(), "{fan_type}: got {warnings:?}");
            let mut cfg = specs
                .iter()
                .find(|spec| spec.name == "Ventilation Fan")
                .expect("the ventilation fan must resolve")
                .typed_config
                .clone()
                .expect("ventilation spec carries typed config");
            let mut zone_map = hares_types::ZoneMap::new();
            zone_map
                .insert(hares_types::ZoneRecord::new(
                    ZoneId(1),
                    "conditioned",
                    hares_types::SpaceKind::Indoor,
                    hares_types::Conditioning::Conditioned,
                ))
                .expect("unique zone");
            cfg.zone_map = Some(zone_map);
            let mut fan = Ventilation::new(cfg.clone());
            fan.init(&cfg, &env)
                .unwrap_or_else(|err| panic!("{fan_type}: init failed: {err}"));
            assert_eq!(
                fan.descriptor().equipment_type,
                "SupplyFan",
                "{fan_type} must resolve to the supply-fan equipment type"
            );
            let mut ports = PortSlots::from_declarations(fan.ports());
            fan.step(&env, std::time::Duration::from_secs(300), &mut ports)
                .unwrap_or_else(|err| panic!("{fan_type}: step failed: {err}"));
            let supply = fan
                .telemetry()
                .get(telemetry_keys::VENT_SUPPLY_FAN_POWER_W)
                .expect("supply fan telemetry");
            let exhaust = fan
                .telemetry()
                .get(telemetry_keys::VENT_EXHAUST_FAN_POWER_W)
                .expect("exhaust fan telemetry");
            assert!(
                supply > 0.0,
                "{fan_type}: supply-side fan power must be published, got {supply}"
            );
            assert_eq!(
                exhaust, 0.0,
                "{fan_type}: exhaust-side fan power must be zero"
            );
        }
    }

    /// An unrecognized `FanType` is a genuine fallback: the missing power
    /// default and the missing ventilation type each surface a structured
    /// warning alongside the tracing line.
    #[test]
    fn unrecognized_fan_type_warns_for_both_fallbacks() {
        let (specs, warnings, log) = resolve_ventilation_with_warnings(
            "<VentilationFan>\
             <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
             <FanType>swamp cooler</FanType><RatedFlowRate>50</RatedFlowRate>\
             </VentilationFan>",
        );
        assert_eq!(specs.len(), 1, "the fan must still resolve");
        assert_eq!(warnings.len(), 2, "got {warnings:?}");
        assert!(warnings.iter().all(|w| w.source.as_ref() == "hpxml"));
        assert!(
            warnings.iter().any(|w| w.message.contains("0.35 W/CFM")),
            "one warning must name the power default, got {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.message.contains("'hrv'")),
            "one warning must name the ventilation-type default, got {warnings:?}"
        );
        assert!(
            log.contains("0.35 W/CFM") && log.contains("defaulting ventilation type to 'hrv'"),
            "both fallbacks must also reach tracing, got:\n{log}"
        );
    }

    #[test]
    fn recognized_fan_type_emits_no_warning() {
        let (specs, warnings, log) = resolve_ventilation_with_warnings(
            "<VentilationFan>\
             <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
             <FanType>exhaust only</FanType><RatedFlowRate>50</RatedFlowRate>\
             </VentilationFan>",
        );
        assert_eq!(specs.len(), 1);
        assert!(warnings.is_empty(), "got {warnings:?}");
        assert!(log.is_empty(), "a recognized fan stays silent, got:\n{log}");
    }

    /// A malformed HRV recovery-efficiency leaf fails the ventilation resolve
    /// with an `InvalidField` naming the element and raw text, rather than
    /// defaulting the effectiveness to zero.
    #[test]
    fn malformed_recovery_efficiency_fails_closed() {
        let details = parse_xml_document(
            "<BuildingDetails><Systems><MechanicalVentilation><VentilationFans>\
             <VentilationFan>\
             <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
             <FanType>heat recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
             <SensibleRecoveryEfficiency>abc</SensibleRecoveryEfficiency>\
             </VentilationFan></VentilationFans></MechanicalVentilation></Systems></BuildingDetails>",
        )
        .expect("parse ventilation details");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let building = building_with_details("<BuildingDetails/>", vec![conditioned_zone()]);
        let err = resolve_ventilation(
            &building,
            &details,
            &DefaultsStore::empty(),
            &mut specs,
            &mut warnings,
        )
        .expect_err("a malformed recovery efficiency must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("SensibleRecoveryEfficiency") && message.contains("abc"),
            "the error must name the element and raw text, got: {message}"
        );
    }

    /// Every malformed, non-finite or negative `UsageMultiplier` under an
    /// appliance fails the resolve with an `InvalidField` naming the element
    /// and the received value, rather than silently falling back to 1.0.
    #[test]
    fn appliance_usage_multiplier_rejects_invalid_values() {
        for (system, element) in [
            ("Clothes Washer", "ClothesWasher"),
            ("Clothes Dryer", "ClothesDryer"),
            ("Dishwasher", "Dishwasher"),
            ("Refrigerator", "Refrigerator"),
            ("Freezer", "Freezer"),
            ("Cooking Range", "CookingRange"),
            ("Microwave", "Microwave"),
            ("Dehumidifier", "Dehumidifier"),
        ] {
            for value in ["abc", "NaN", "Inf", "-Inf", "-1.0"] {
                let err = try_resolve_appliances(
                    &format!(
                        "<{element}><extension><UsageMultiplier>{value}</UsageMultiplier>\
                         </extension></{element}>"
                    ),
                    vec![conditioned_zone()],
                )
                .expect_err("an invalid UsageMultiplier must fail the resolve");
                match err {
                    HpxmlError::InvalidField {
                        path,
                        system_kind,
                        value_received,
                        ..
                    } => {
                        assert_eq!(path, "extension/UsageMultiplier");
                        assert_eq!(system_kind, system);
                        assert_eq!(value_received, value);
                    }
                    other => panic!("{system}: expected InvalidField, got {other:?}"),
                }
            }
        }
    }

    /// An absent `UsageMultiplier` is not an error: the load resolves with its
    /// default energy and no multiplier parameter.
    #[test]
    fn absent_usage_multiplier_is_not_an_error() {
        let specs = resolve_appliances(
            "<Freezer><RatedAnnualkWh>500</RatedAnnualkWh></Freezer>",
            vec![conditioned_zone()],
        );
        let freezer = specs.iter().find(|s| s.name == "Freezer").expect("Freezer");
        assert_eq!(param(freezer, "annual_electric_j"), Some(500.0 * 3.6e6));
        assert_eq!(param(freezer, "usage_multiplier"), None);
    }

    /// The non-`ScheduledLoad` appliances have no runtime multiplier reader,
    /// so no dead `usage_multiplier` key may survive on the spec.
    #[test]
    fn non_scheduled_appliances_drop_the_dead_usage_multiplier_key() {
        let specs = resolve_appliances(
            "<ClothesWasher><extension><UsageMultiplier>2</UsageMultiplier></extension></ClothesWasher>\
             <ClothesDryer><FuelType>electricity</FuelType>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></ClothesDryer>\
             <Dishwasher><extension><UsageMultiplier>2</UsageMultiplier></extension></Dishwasher>\
             <CookingRange><FuelType>electricity</FuelType>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></CookingRange>\
             <Microwave><extension><UsageMultiplier>2</UsageMultiplier></extension></Microwave>\
             <Dehumidifier><extension><UsageMultiplier>2</UsageMultiplier></extension></Dehumidifier>",
            vec![conditioned_zone()],
        );
        for name in [
            "Clothes Washer",
            "Clothes Dryer",
            "Dishwasher",
            "Cooking Range",
            "Microwave",
            "Dehumidifier",
        ] {
            let spec = specs.iter().find(|s| s.name == name).expect(name);
            assert!(
                !spec.parameters.contains_key("usage_multiplier"),
                "{name} must not leak a dead usage_multiplier key"
            );
        }
    }

    /// ClothesDryer, CookingRange and Microwave scale both explicit-energy
    /// and formula energy by `UsageMultiplier` exactly once, across electric
    /// and gas carriers.
    #[test]
    fn explicit_energy_appliances_apply_usage_multiplier_once() {
        let dryer = resolve_appliances(
            "<ClothesDryer><FuelType>electricity</FuelType><RatedAnnualkWh>500</RatedAnnualkWh>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></ClothesDryer>",
            vec![conditioned_zone()],
        );
        let dryer = dryer
            .iter()
            .find(|s| s.name == "Clothes Dryer")
            .expect("dryer");
        assert_eq!(param(dryer, "annual_electric_j"), Some(1000.0 * 3.6e6));

        let adjusted_dryer = resolve_appliances(
            "<ClothesDryer><FuelType>electricity</FuelType>\
             <extension><AdjustedAnnualkWh>500</AdjustedAnnualkWh>\
             <UsageMultiplier>2</UsageMultiplier></extension></ClothesDryer>",
            vec![conditioned_zone()],
        );
        let adjusted_dryer = adjusted_dryer
            .iter()
            .find(|s| s.name == "Clothes Dryer")
            .expect("adjusted dryer");
        assert_eq!(
            param(adjusted_dryer, "annual_electric_j"),
            Some(1000.0 * 3.6e6)
        );

        let gas_dryer = resolve_appliances(
            "<ClothesDryer><FuelType>natural gas</FuelType>\
             <Load><Units>therm/year</Units><Value>30</Value></Load>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></ClothesDryer>",
            vec![conditioned_zone()],
        );
        let gas_dryer = gas_dryer
            .iter()
            .find(|s| s.name == "Clothes Dryer")
            .expect("gas dryer");
        let expected_j = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(60.0)
            .get::<uom::si::energy::joule>();
        assert_eq!(param(gas_dryer, "annual_gas_j"), Some(expected_j));

        let range = resolve_appliances(
            "<CookingRange><FuelType>electricity</FuelType>\
             <Load><Units>kWh/year</Units><Value>300</Value></Load>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></CookingRange>",
            vec![conditioned_zone()],
        );
        let range = range
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("range");
        assert_eq!(param(range, "annual_electric_j"), Some(600.0 * 3.6e6));

        let microwave = resolve_appliances(
            "<Microwave><RatedAnnualkWh>100</RatedAnnualkWh>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></Microwave>",
            vec![conditioned_zone()],
        );
        let microwave = microwave
            .iter()
            .find(|s| s.name == "Microwave")
            .expect("microwave");
        assert_eq!(param(microwave, "annual_electric_j"), Some(200.0 * 3.6e6));

        let microwave_load = resolve_appliances(
            "<Microwave><Load><Units>kWh/year</Units><Value>100</Value></Load>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></Microwave>",
            vec![conditioned_zone()],
        );
        let microwave_load = microwave_load
            .iter()
            .find(|s| s.name == "Microwave")
            .expect("microwave annual load");
        assert_eq!(
            param(microwave_load, "annual_electric_j"),
            Some(200.0 * 3.6e6)
        );

        // A gas CookingRange explicit Load scales the gas carrier once.
        let gas_range = resolve_appliances(
            "<CookingRange><FuelType>natural gas</FuelType>\
             <Load><Units>therm/year</Units><Value>30</Value></Load>\
             <extension><UsageMultiplier>2</UsageMultiplier></extension></CookingRange>",
            vec![conditioned_zone()],
        );
        let gas_range = gas_range
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("gas range");
        let expected_j = uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(60.0)
            .get::<uom::si::energy::joule>();
        let actual_j = param(gas_range, "annual_gas_j").expect("annual_gas_j");
        assert!(
            (actual_j - expected_j).abs() < 1.0,
            "the gas carrier must scale once, expected {expected_j}, got {actual_j}"
        );
        assert_eq!(param(gas_range, "annual_electric_j"), None);
    }

    /// A malformed, non-finite or negative prefixed `UsageMultiplier` under
    /// lighting fails with the prefixed path.
    #[test]
    fn lighting_usage_multiplier_rejects_invalid_values() {
        for value in ["abc", "NaN", "Inf", "-Inf", "-1.0"] {
            let details = format!(
                "<BuildingDetails>\
                 <BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <Enclosure><Walls/></Enclosure>\
                 <Lighting><LightingGroup><Location>interior</Location>\
                 <LightingType><LightEmittingDiode/></LightingType>\
                 <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>\
                 <Load><Units>kWh/year</Units><Value>1000</Value></Load></LightingGroup>\
                 <extension><InteriorUsageMultiplier>{value}</InteriorUsageMultiplier>\
                 </extension></Lighting></BuildingDetails>"
            );
            let building = building_with_details(&details, vec![conditioned_zone()]);
            let mut specs = Vec::new();
            let err = resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect_err("an invalid lighting multiplier must fail");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "extension/InteriorUsageMultiplier");
                    assert_eq!(system_kind, "Lighting");
                    assert_eq!(value_received, value);
                }
                other => panic!("expected InvalidField, got {other:?}"),
            }
        }
    }

    /// A plug load's malformed `UsageMultiplier` fails with the plug's own
    /// system label.
    #[test]
    fn plug_load_usage_multiplier_rejects_invalid_values() {
        let details = "<BuildingDetails>\
             <MiscLoads><PlugLoad><PlugLoadType>other</PlugLoadType>\
             <Load><Units>kWh/year</Units><Value>1000</Value></Load>\
             <extension><UsageMultiplier>bad</UsageMultiplier></extension>\
             </PlugLoad></MiscLoads></BuildingDetails>";
        let building = building_with_details(details, vec![conditioned_zone()]);
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an invalid plug load multiplier must fail");
        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                value_received,
                ..
            } => {
                assert_eq!(path, "extension/UsageMultiplier");
                assert_eq!(system_kind, "MELs");
                assert_eq!(value_received, "bad");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// Fuel loads use the same fail-closed boundary as electric plug loads.
    #[test]
    fn fuel_load_usage_multiplier_rejects_invalid_values() {
        let details = "<BuildingDetails><MiscLoads><FuelLoad>\
             <SystemIdentifier id=\"fireplace1\"/><FuelLoadType>fireplace</FuelLoadType>\
             <Load><Units>therm/year</Units><Value>100</Value></Load>\
             <extension><UsageMultiplier>bad</UsageMultiplier></extension>\
             </FuelLoad></MiscLoads></BuildingDetails>";
        let building = building_with_details(details, vec![conditioned_zone()]);
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("an invalid fuel-load multiplier must fail");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "extension/UsageMultiplier",
                    system_kind: "Gas Fireplace",
                    system_id: ref id,
                    value_received: ref received,
                    ..
                } if id == "fireplace1" && received == "bad"
            ),
            "expected a fuel-load InvalidField, got {err:?}"
        );
    }

    /// The Ceiling Fan parses its own extension (usage multiplier and schedule
    /// fractions) and fails closed on an invalid multiplier.
    #[test]
    fn ceiling_fan_reads_its_extension_and_rejects_invalid_multipliers() {
        let valid = "<BuildingDetails>\
             <BuildingSummary><BuildingConstruction>\
             <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
             <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/><Count>1</Count>\
             <Airflow><Efficiency>70</Efficiency></Airflow>\
             <extension><UsageMultiplier>2.5</UsageMultiplier>\
             <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1</WeekdayScheduleFractions>\
             </extension></CeilingFan></Lighting></BuildingDetails>";
        let (specs, _) = resolve_details_with_warnings(valid, vec![conditioned_zone()]);
        let fan = specs
            .iter()
            .find(|s| s.name == "Ceiling Fan")
            .expect("Ceiling Fan spec");
        assert_eq!(param(fan, "usage_multiplier"), Some(2.5));
        assert!(param(fan, "annual_electric_j").is_some_and(|j| j > 0.0));
        assert!(param_f64s(fan, "weekday_schedule_fractions").is_some());

        for value in ["abc", "NaN", "-1"] {
            let details = format!(
                "<BuildingDetails>\
                 <BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/><Count>1</Count>\
                 <Airflow><Efficiency>70</Efficiency></Airflow>\
                 <extension><UsageMultiplier>{value}</UsageMultiplier></extension>\
                 </CeilingFan></Lighting></BuildingDetails>"
            );
            let building = building_with_details(&details, vec![conditioned_zone()]);
            let mut specs = Vec::new();
            let err = resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect_err("an invalid ceiling fan multiplier must fail");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        system_kind: "Ceiling Fan",
                        ..
                    }
                ),
                "expected an InvalidField naming Ceiling Fan, got {err:?}"
            );
        }
    }

    /// Basement lighting reads `InteriorUsageMultiplier` and the interior
    /// schedule fractions, and keeps its annual energy unscaled.
    #[test]
    fn basement_lighting_reads_the_interior_multiplier_and_fractions() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site><SiteType>suburban</SiteType></Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1000</ConditionedFloorArea>
                      <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Foundations>
                      <Foundation>
                        <FoundationType><Basement><Conditioned>true</Conditioned></Basement></FoundationType>
                      </Foundation>
                    </Foundations>
                  </Enclosure>
                  <Lighting>
                    <LightingGroup>
                      <Location>basement</Location>
                      <LightingType><LightEmittingDiode/></LightingType>
                      <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>1000</Value>
                      </Load>
                    </LightingGroup>
                    <extension>
                      <InteriorUsageMultiplier>1.5</InteriorUsageMultiplier>
                      <InteriorWeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1</InteriorWeekdayScheduleFractions>
                    </extension>
                  </Lighting>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = parse_building(xml).expect("building should parse");
        let mut specs = Vec::new();
        resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("resolve_scheduled_loads");
        let basement = specs
            .iter()
            .find(|s| s.name == "Basement Lighting")
            .expect("Basement Lighting spec");
        assert_eq!(param(basement, "usage_multiplier"), Some(1.5));
        assert_eq!(param(basement, "annual_electric_j"), Some(1000.0 * 3.6e6));
        assert!(
            param_f64s(basement, "weekday_schedule_fractions").is_some(),
            "basement lighting must read the interior schedule fractions"
        );
    }

    /// The ceiling fan's own `MonthlyScheduleMultipliers` takes precedence,
    /// and the `Lighting/extension/CeilingFanMonthlyScheduleMultipliers`
    /// fallback applies when it omits them.
    #[test]
    fn ceiling_fan_month_multipliers_prefer_its_own_extension_with_a_lighting_fallback() {
        let details = |fan_extension: &str| {
            format!(
                "<BuildingDetails>\
                 <BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/><Count>1</Count>\
                 <Airflow><Efficiency>70</Efficiency></Airflow>\
                 <extension><UsageMultiplier>1.0</UsageMultiplier>{fan_extension}</extension>\
                 </CeilingFan>\
                 <extension><CeilingFanMonthlyScheduleMultipliers>0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5</CeilingFanMonthlyScheduleMultipliers></extension>\
                 </Lighting></BuildingDetails>"
            )
        };
        let resolve = |xml: &str| {
            let (specs, _) = resolve_details_with_warnings(xml, vec![conditioned_zone()]);
            let fan = specs
                .iter()
                .find(|s| s.name == "Ceiling Fan")
                .expect("Ceiling Fan spec");
            param_f64s(fan, "month_multipliers").expect("month_multipliers")
        };

        // Its own extension wins over the Lighting fallback.
        assert_eq!(
            resolve(&details(
                "<MonthlyScheduleMultipliers>1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0</MonthlyScheduleMultipliers>"
            )),
            vec![1.0; 12]
        );
        // With none of its own, the Lighting extension's prefixed form applies.
        assert_eq!(resolve(&details("")), vec![0.5; 12]);
    }

    fn ceiling_fan_details(summary: &str, fan_body: &str) -> String {
        format!(
            "<BuildingDetails>\
             <BuildingSummary>{summary}</BuildingSummary>\
             <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/>{fan_body}</CeilingFan></Lighting>\
             </BuildingDetails>"
        )
    }

    fn ceiling_fan_annual_kwh(fan_body: &str) -> f64 {
        let summary =
            "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>";
        let (specs, _) = resolve_details_with_warnings(
            &ceiling_fan_details(summary, fan_body),
            vec![conditioned_zone()],
        );
        let fan = specs
            .iter()
            .find(|s| s.name == "Ceiling Fan")
            .expect("Ceiling Fan spec");
        param(fan, "annual_electric_j").expect("annual_electric_j") / 3.6e6
    }

    #[test]
    fn ceiling_fan_label_energy_use_precedes_efficiency_and_defaults_to_42_6_w() {
        let label = ceiling_fan_annual_kwh(
            "<Count>1</Count><LabelEnergyUse>50</LabelEnergyUse>\
             <Airflow><Efficiency>70.4</Efficiency></Airflow>",
        );
        let expected_label = 50.0 * 10.5 * 365.0 / 1000.0;
        assert!(
            (label - expected_label).abs() <= 1e-12,
            "label energy use must win over efficiency: got {label}, wanted {expected_label}"
        );

        let efficiency = ceiling_fan_annual_kwh(
            "<Count>1</Count><Airflow><Efficiency>70.4</Efficiency></Airflow>",
        );
        let expected_efficiency = 3000.0 / 70.4 * 10.5 * 365.0 / 1000.0;
        assert!(
            (efficiency - expected_efficiency).abs() <= 1e-12,
            "efficiency formula mismatch: got {efficiency}, wanted {expected_efficiency}"
        );

        let defaulted = ceiling_fan_annual_kwh("<Count>1</Count>");
        let expected_default = 3000.0 / (3000.0 / 42.6) * 10.5 * 365.0 / 1000.0;
        assert!(
            (defaulted - expected_default).abs() <= 1e-12,
            "omitted label and efficiency must default to 42.6 W: got {defaulted}, \
             wanted {expected_default}"
        );

        let malformed = ceiling_fan_details(
            "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>",
            "<Count>1</Count><LabelEnergyUse>abc</LabelEnergyUse>",
        );
        let building = building_with_details(&malformed, vec![conditioned_zone()]);
        let mut specs = Vec::new();
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("a malformed label energy use must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("LabelEnergyUse") && message.contains("abc"),
            "the error must name the element and raw text, got: {message}"
        );
    }

    #[test]
    fn ceiling_fan_omitted_count_uses_raw_bedrooms_plus_one() {
        let summary = "<BuildingConstruction><NumberofBedrooms>4</NumberofBedrooms></BuildingConstruction>\
                       <BuildingOccupancy><NumberofResidents>3</NumberofResidents></BuildingOccupancy>";
        let (specs, _) = resolve_details_with_warnings(
            &ceiling_fan_details(summary, "<Airflow><Efficiency>70.4</Efficiency></Airflow>"),
            vec![conditioned_zone()],
        );
        let fan = specs
            .iter()
            .find(|s| s.name == "Ceiling Fan")
            .expect("Ceiling Fan spec");
        assert_eq!(param(fan, "count"), Some(5.0));
        let expected_kwh = 5.0 * 3000.0 / 70.4 * 10.5 * 365.0 / 1000.0;
        let got_kwh = param(fan, "annual_electric_j").expect("annual energy") / 3.6e6;
        assert!(
            (got_kwh - expected_kwh).abs() <= 1e-12,
            "five raw bedrooms + 1 fans: got {got_kwh}, wanted {expected_kwh}"
        );
    }

    #[test]
    fn ceiling_fan_with_zero_residents_emits_a_zero_energy_spec() {
        let summary = "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>\
                       <BuildingOccupancy><NumberofResidents>0</NumberofResidents></BuildingOccupancy>";
        let (specs, _) = resolve_details_with_warnings(
            &ceiling_fan_details(
                summary,
                "<Count>2</Count><LabelEnergyUse>50</LabelEnergyUse>",
            ),
            vec![conditioned_zone()],
        );
        let fan = specs
            .iter()
            .find(|s| s.name == "Ceiling Fan")
            .expect("Ceiling Fan spec");
        assert_eq!(param(fan, "annual_electric_j"), Some(0.0));
    }

    #[test]
    fn ceiling_fan_negative_count_fails_closed() {
        let summary =
            "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>";
        let details = ceiling_fan_details(
            summary,
            "<Count>-2</Count><LabelEnergyUse>50</LabelEnergyUse>",
        );
        let building = building_with_details(&details, vec![conditioned_zone()]);
        let mut specs = Vec::new();

        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("a negative physical fan count must not become negative annual energy");

        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "CeilingFan/Count",
                    system_kind: "Ceiling Fan",
                    system_id: ref id,
                    ..
                } if id == "cf1"
            ),
            "the error must locate the invalid fan count: {err}"
        );
    }

    #[test]
    fn ceiling_fan_rejects_negative_month_multipliers() {
        let negative = "-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0,-1.0";
        let summary =
            "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>";

        let own_details = ceiling_fan_details(
            summary,
            &format!(
                "<Count>1</Count><extension><MonthlyScheduleMultipliers>{negative}</MonthlyScheduleMultipliers></extension>"
            ),
        );
        let own_building = building_with_details(&own_details, vec![conditioned_zone()]);
        let own_err = resolve_scheduled_loads(
            &own_building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("negative CeilingFan/extension month multipliers must fail closed");
        assert!(
            matches!(
                own_err,
                HpxmlError::InvalidField {
                    path: "extension/MonthlyScheduleMultipliers",
                    system_kind: "Ceiling Fan",
                    system_id: ref id,
                    ..
                } if id == "cf1"
            ),
            "expected located InvalidField for ceiling fan extension multipliers, got {own_err}"
        );

        let fallback_xml = format!(
            "<BuildingDetails>\
             <BuildingSummary>{summary}</BuildingSummary>\
             <Lighting><CeilingFan><SystemIdentifier id=\"cf1\"/><Count>1</Count></CeilingFan>\
             <extension><CeilingFanMonthlyScheduleMultipliers>{negative}</CeilingFanMonthlyScheduleMultipliers></extension>\
             </Lighting></BuildingDetails>"
        );
        let fallback_building = building_with_details(&fallback_xml, vec![conditioned_zone()]);
        let fallback_err = resolve_scheduled_loads(
            &fallback_building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("negative Lighting/extension ceiling fan month multipliers must fail closed");
        assert!(
            matches!(
                fallback_err,
                HpxmlError::InvalidField {
                    path: "Lighting/extension/CeilingFanMonthlyScheduleMultipliers",
                    system_kind: "Ceiling Fan",
                    system_id: ref id,
                    ..
                } if id == "cf1"
            ),
            "expected located InvalidField for lighting fallback multipliers, got {fallback_err}"
        );
    }

    #[test]
    fn ceiling_fan_omits_month_multipliers_when_no_extension_array_is_declared() {
        let summary =
            "<BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction>";
        let (specs, _) = resolve_details_with_warnings(
            &ceiling_fan_details(
                summary,
                "<Count>1</Count><extension><UsageMultiplier>1.5</UsageMultiplier></extension>",
            ),
            vec![conditioned_zone()],
        );
        let fan = specs
            .iter()
            .find(|s| s.name == "Ceiling Fan")
            .expect("Ceiling Fan spec");
        assert!(
            !fan.parameters.contains_key("month_multipliers"),
            "an absent month array must stay absent, not become an empty array: {:?}",
            fan.parameters.get("month_multipliers")
        );
    }

    /// Gas appliance formulas scale both their electric parasitic energy and
    /// their combustion energy once.
    #[test]
    fn gas_appliance_formulas_scale_both_energy_carriers_once() {
        for (name, element) in [
            ("Clothes Dryer", "ClothesDryer"),
            ("Cooking Range", "CookingRange"),
        ] {
            let resolve = |multiplier: f64| {
                let xml = format!(
                    "<{element}><FuelType>natural gas</FuelType>\
                     <extension><UsageMultiplier>{multiplier}</UsageMultiplier></extension>\
                     </{element}>"
                );
                let specs = resolve_appliances(&xml, vec![conditioned_zone()]);
                let spec = specs.iter().find(|s| s.name == name).expect(name);
                (
                    param(spec, "annual_electric_j").expect("electric formula energy"),
                    param(spec, "annual_gas_j").expect("gas formula energy"),
                )
            };
            let baseline = resolve(1.0);
            let doubled = resolve(2.0);
            for (key, base, scaled) in [
                ("annual_electric_j", baseline.0, doubled.0),
                ("annual_gas_j", baseline.1, doubled.1),
            ] {
                assert!(
                    (scaled - base * 2.0).abs() <= 1e-12 * base,
                    "{name} {key}: baseline={base}, doubled={scaled}"
                );
            }
        }
    }

    /// An EV plug load does not use the multiplier for vehicle sizing, but a
    /// present malformed value still fails closed at the HPXML boundary.
    #[test]
    fn electric_vehicle_plug_load_rejects_invalid_usage_multiplier() {
        for value in ["bad", "NaN", "Inf", "-Inf", "-1"] {
            let details = format!(
                "<BuildingDetails><MiscLoads><PlugLoad>\
                 <SystemIdentifier id=\"ev1\"/>\
                 <PlugLoadType>electric vehicle charging</PlugLoadType>\
                 <Load><Units>kWh/year</Units><Value>2000</Value></Load>\
                 <extension><UsageMultiplier>{value}</UsageMultiplier></extension>\
                 </PlugLoad></MiscLoads></BuildingDetails>"
            );
            let building = building_with_details(&details, vec![conditioned_zone()]);
            let err = resolve_scheduled_loads(
                &building,
                &DefaultsStore::empty(),
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .expect_err("an invalid EV plug-load multiplier must fail");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path: "extension/UsageMultiplier",
                        system_kind: "Electric Vehicle",
                        system_id: ref id,
                        value_received: ref received,
                        ..
                    } if id == "ev1" && received == value
                ),
                "{value}: expected an EV InvalidField, got {err:?}"
            );
        }
    }

    /// A lighting extension is validated even when no location emits a load.
    #[test]
    fn unused_lighting_extension_rejects_invalid_usage_multiplier() {
        let details = "<BuildingDetails><Lighting><extension>\
             <InteriorUsageMultiplier>bad</InteriorUsageMultiplier>\
             </extension></Lighting></BuildingDetails>";
        let building = building_with_details(details, vec![conditioned_zone()]);
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("an invalid lighting multiplier must fail without a lighting group");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "extension/InteriorUsageMultiplier",
                    system_kind: "Lighting",
                    value_received: ref received,
                    ..
                } if received == "bad"
            ),
            "expected an interior-lighting InvalidField, got {err:?}"
        );
    }

    /// A lighting group skipped because its space is absent still has its
    /// declared multiplier validated rather than silently accepting bad input.
    #[test]
    fn skipped_lighting_rejects_invalid_usage_multiplier() {
        let details = "<BuildingDetails><Enclosure><Walls/></Enclosure>\
             <Lighting><LightingGroup><Location>garage</Location>\
             <LightingType><LightEmittingDiode/></LightingType>\
             <FractionofUnitsInLocation>1</FractionofUnitsInLocation></LightingGroup>\
             <extension><GarageUsageMultiplier>bad</GarageUsageMultiplier></extension>\
             </Lighting></BuildingDetails>";
        let building = building_with_details(details, vec![conditioned_zone()]);
        let err = resolve_scheduled_loads(
            &building,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("an invalid multiplier on skipped garage lighting must fail");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "extension/GarageUsageMultiplier",
                    system_kind: "Lighting",
                    value_received: ref received,
                    ..
                } if received == "bad"
            ),
            "expected a garage-lighting InvalidField, got {err:?}"
        );
    }
}
