//! Distributed energy resource (PV, battery, EV, generator) resolution from HPXML.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use hares_equipment::ev::parse_charging_level;
use hares_equipment::{
    BatteryConfig, EV_AC_MAX_CHARGING_POWER_W, EvConfig, GeneratorConfig,
    PVWATTS_DEFAULT_DC_AC_RATIO, PVWATTS_MAX_NOMINAL_EFFICIENCY, PvConfig, PvIamConfig,
    PvInverterModelConfig, PvMountLocation,
};
use hares_types::{FuelType, IslandTransfer, Warning, parse_trimmed_f64};

use super::HpxmlError;
use super::building::XmlNode;
use super::equipment::{EquipmentSpec, build_typed_spec};
use super::xml_helpers::{child_energy_j, child_f64, child_text, element_id, parse_fuel};

use super::elements::*;
use crate::defaults::DefaultsStore;

/// kBtu → kWh: 1 kBtu(IT) = 0.293_071_07 kWh exactly.
const KBTU_TO_KWH: f64 = 0.293_071_07;

/// OS-HPXML default inverter efficiency when `<InverterEfficiency>` is omitted
/// or the PV system references no inverter.
const HPXML_DEFAULT_INVERTER_EFFICIENCY: f64 = 0.96;

/// De Soto physical IAM cover parameters for HPXML arrays: glass extinction
/// and cover thickness, with the ordinary-glass refractive index for
/// Standard, ThinFilm and omitted module types and the Sjerps-Koomen
/// effective antireflective index for Premium modules.
const HPXML_PV_IAM_N_STANDARD: f64 = 1.526;
const HPXML_PV_IAM_N_PREMIUM: f64 = 1.3;
const HPXML_PV_IAM_EXTINCTION_PER_M: f64 = 4.0;
const HPXML_PV_IAM_THICKNESS_M: f64 = 0.002;

/// The array azimuth: `ArrayAzimuth`, or else the azimuth OS-HPXML derives
/// from `ArrayOrientation` (`defaults.rb` `apply_pv_systems` through
/// `get_azimuth_from_orientation`), recorded as a warning naming the array.
/// OS-HPXML requires one of the two (EPvalidator.sch).
fn pv_array_azimuth_deg(
    pv: &XmlNode,
    pv_id: &str,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<f64, HpxmlError> {
    if let Some(azimuth_deg) = child_f64(pv, &ARRAY_AZIMUTH)? {
        return Ok(azimuth_deg);
    }
    let Some(orientation) = child_text(pv, &ARRAY_ORIENTATION) else {
        return Err(HpxmlError::MissingField {
            path: "PVSystem/ArrayAzimuth",
            system_kind: "PV",
            system_id: pv_id.to_string(),
            reason: "OS-HPXML requires ArrayAzimuth or ArrayOrientation (EPvalidator.sch); \
                     neither is given",
        });
    };
    let orientation = orientation.trim().to_ascii_lowercase();
    let azimuth_deg = match orientation.as_str() {
        "north" => 0.0,
        "northeast" => 45.0,
        "east" => 90.0,
        "southeast" => 135.0,
        "south" => 180.0,
        "southwest" => 225.0,
        "west" => 270.0,
        "northwest" => 315.0,
        _ => {
            return Err(HpxmlError::Parse(
                format!("PV system `{pv_id}` has unknown ArrayOrientation `{orientation}`").into(),
            ));
        }
    };
    warnings.push(Warning::new(
        "hpxml",
        format!(
            "PV system '{pv_id}' has no ArrayAzimuth; using {azimuth_deg}° from its \
             ArrayOrientation '{orientation}' (OS-HPXML defaults.rb)"
        ),
    ));
    Ok(azimuth_deg)
}

/// The array's mount location: `PVSystem/Location`, or `Roof` when the
/// optional element is absent (OS-HPXML `defaults.rb` `apply_pv_systems`
/// defaults an omitted location to `roof` with no warning). HPXML v4.0/v5.0
/// enumerate strictly `roof`, `ground` and `other`; any other text, including
/// empty, is invalid and fails closed.
fn pv_mount_location(
    pv: &XmlNode,
    pv_id: &str,
) -> std::result::Result<PvMountLocation, HpxmlError> {
    let Some(location) = pv.child(&LOCATION) else {
        return Ok(PvMountLocation::Roof);
    };
    let raw = location.text.clone();
    match raw.trim().to_ascii_lowercase().as_str() {
        "roof" => Ok(PvMountLocation::Roof),
        "ground" => Ok(PvMountLocation::Ground),
        "other" => Ok(PvMountLocation::Other),
        _ => Err(HpxmlError::InvalidField {
            path: "PVSystem/Location",
            system_kind: "PV",
            system_id: pv_id.to_string(),
            value_received: raw,
            reason: "PVSystem/Location is one of roof, ground or other (HPXML v4.0/v5.0)".into(),
        }),
    }
}

/// Read and validate an inverter's `<InverterEfficiency>`.
///
/// Absent is `Ok(None)`; a present value must be a finite number in `(0, 1]`,
/// otherwise the resolve fails closed with a located `InvalidField`.
fn pv_inverter_efficiency(
    inverter: &XmlNode,
    inverter_id: &str,
) -> std::result::Result<Option<f64>, HpxmlError> {
    let Some(node) = inverter.child(&INVERTER_EFFICIENCY) else {
        return Ok(None);
    };
    let raw = node.text.trim();
    parse_trimmed_f64(raw)
        .filter(|eff| *eff > 0.0 && *eff <= 1.0)
        .map(Some)
        .ok_or_else(|| HpxmlError::InvalidField {
            path: "Inverter/InverterEfficiency",
            system_kind: "PV",
            system_id: inverter_id.to_string(),
            value_received: raw.to_string(),
            reason: "inverter efficiency must be finite and within (0, 1]".into(),
        })
}

pub(super) fn resolve_pv(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let Some(photovoltaics) = details.path(&[&SYSTEMS, &PHOTOVOLTAICS]) else {
        return Ok(());
    };

    let mut inverter_ids: HashSet<String> = HashSet::new();
    let mut inverter_eff_by_id: HashMap<String, f64> = HashMap::new();
    let mut inverter_cap_w_by_id: HashMap<String, f64> = HashMap::new();
    for inverter in photovoltaics.children_named(&INVERTER) {
        let id = element_id(inverter);
        if let Some(eff) = pv_inverter_efficiency(inverter, id.as_deref().unwrap_or("unknown"))?
            && let Some(id) = &id
        {
            inverter_eff_by_id.insert(id.clone(), eff);
        }
        let Some(id) = id else {
            continue;
        };
        inverter_ids.insert(id.clone());
        // The inverter's MaxPowerOutput enters in W, stored in W: no
        // conversion on either side.
        if let Some(max_power_w) = child_f64(inverter, &MAX_POWER_OUTPUT)? {
            inverter_cap_w_by_id.insert(id, max_power_w);
        }
    }

    for pv in photovoltaics.children_named(&PV_SYSTEM) {
        let pv_id_opt = element_id(pv);
        let pv_id = pv_id_opt.clone().unwrap_or_else(|| "unknown".to_string());
        if let Some(tracking) = child_text(pv, &TRACKING)
            && !tracking.trim().eq_ignore_ascii_case("fixed")
        {
            return Err(HpxmlError::Parse(format!(
                    "PV system `{pv_id}` uses unsupported tracking mode `{}`; only `fixed` is supported",
                    tracking.trim()
                ).into()));
        }

        let inverter_id = if let Some(attached) = pv.child(&ATTACHED_TO_INVERTER) {
            let idref = attached.attrs.get("idref");
            let Some(resolved) = idref
                .map(String::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty() && inverter_ids.contains(*id))
            else {
                return Err(HpxmlError::InvalidField {
                    path: "PVSystem/AttachedToInverter",
                    system_kind: "PV",
                    system_id: pv_id,
                    value_received: idref.cloned().unwrap_or_default(),
                    reason: "the AttachedToInverter idref must name a declared Inverter".into(),
                });
            };
            Some(resolved)
        } else {
            None
        };
        let explicit_inverter_eff = inverter_id
            .and_then(|id| inverter_eff_by_id.get(id))
            .copied();
        let inverter_capacity_w = inverter_id
            .and_then(|id| inverter_cap_w_by_id.get(id))
            .copied();
        let resolved_inverter_eff =
            explicit_inverter_eff.unwrap_or(HPXML_DEFAULT_INVERTER_EFFICIENCY);
        let (inverter_efficiency, inverter_model) =
            if resolved_inverter_eff <= PVWATTS_MAX_NOMINAL_EFFICIENCY {
                (
                    None,
                    Some(PvInverterModelConfig::PvWatts {
                        nominal_efficiency: resolved_inverter_eff,
                        dc_ac_ratio: PVWATTS_DEFAULT_DC_AC_RATIO,
                    }),
                )
            } else {
                warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "PV system '{pv_id}' declares InverterEfficiency {resolved_inverter_eff}, \
                         above the PVWatts part-load limit {PVWATTS_MAX_NOMINAL_EFFICIENCY}; the \
                         PVWatts curve is bounded there to satisfy the First Law, so the flat \
                         scalar inverter efficiency is used instead"
                    ),
                ));
                (Some(resolved_inverter_eff), None)
            };

        // The array's MaxPowerOutput enters in W and is stored in W: no
        // conversion on either side.
        let capacity_w = child_f64(pv, &MAX_POWER_OUTPUT)?.ok_or_else(|| HpxmlError::MissingField {
                path: "PVSystem/MaxPowerOutput",
                system_kind: "PV",
                system_id: pv_id.clone(),
                reason:
                    "DC nameplate power (W) is required to size the array; no silent default permitted",
            })?;

        let tilt_deg = child_f64(pv, &ARRAY_TILT)?.ok_or_else(|| HpxmlError::MissingField {
            path: "PVSystem/ArrayTilt",
            system_kind: "PV",
            system_id: pv_id.clone(),
            reason: "array tilt (deg) is required by OS-HPXML (EPvalidator.sch) and has no default",
        })?;
        let azimuth_deg = pv_array_azimuth_deg(pv, &pv_id, warnings)?;
        let mount_location = pv_mount_location(pv, &pv_id)?;
        let module_type = child_text(pv, &MODULE_TYPE);
        // Roof arrays take the roof-mounted NOCT; ground and other mounts take
        // the open-rack NOCT, because OS-HPXML branches only on roof versus
        // ground. The derived NOCT stays authoritative (`noct_c: None`).
        let array_type = match mount_location {
            PvMountLocation::Roof => "RoofMounted",
            PvMountLocation::Ground | PvMountLocation::Other => "OpenRack",
        };
        let iam_n = match module_type.as_deref().map(str::trim) {
            Some(module) if module.eq_ignore_ascii_case("premium") => HPXML_PV_IAM_N_PREMIUM,
            _ => HPXML_PV_IAM_N_STANDARD,
        };

        let cfg = PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w,
            tilt_deg: Some(tilt_deg),
            azimuth_deg: Some(azimuth_deg),
            mount_location,
            attached_boundary_id: None,
            module_type,
            noct_c: None,
            array_type: Some(array_type.to_string()),
            system_losses_fraction: child_f64(pv, &SYSTEM_LOSSES_FRACTION)?,
            inverter_efficiency,
            inverter_capacity_w,
            // HPXML declares an inverter's maximum active output only, so an
            // omitted apparent-power rating resolves to that rating.
            inverter_capacity_va: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            iam: Some(PvIamConfig::Physical {
                n: iam_n,
                k_per_m: HPXML_PV_IAM_EXTINCTION_PER_M,
                thickness_m: HPXML_PV_IAM_THICKNESS_M,
            }),
            inverter_model,
            bifacial: None,
            export_limit_w: None,
            arrays: None,
            der_1547: None,
        };

        let mut spec = build_typed_spec("PV".to_string(), FuelType::Electric, cfg, defaults)?;
        spec.system_id = pv_id_opt;
        specs.push(spec);
    }

    Ok(())
}

pub(super) fn resolve_batteries(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
) -> std::result::Result<(), HpxmlError> {
    let Some(batteries) = details.path(&[&SYSTEMS, &BATTERIES]) else {
        return Ok(());
    };

    for battery in batteries.children_named(&BATTERY) {
        let battery_id_opt = element_id(battery);
        let battery_id = battery_id_opt
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        // RatedPowerOutput enters in W, stored in W: no conversion on
        // either side.
        let rated_power_w = child_f64(battery, &RATED_POWER_OUTPUT)?.ok_or_else(|| HpxmlError::MissingField {
                path: "Battery/RatedPowerOutput",
                system_kind: "Battery",
                system_id: battery_id.clone(),
                reason:
                    "rated charge/discharge power (W) is required to size the inverter; no silent default permitted",
            })?;
        // The nominal capacity's supported energy declaration is converted
        // once, with uom, where it is read. An absent element is a missing
        // field; a present but unusable one (malformed, unknown-unit,
        // non-positive) is an invalid field.
        let capacity_j = required_energy_j(
            battery,
            &NOMINAL_CAPACITY,
            "Battery/NominalCapacity",
            "Battery",
            &battery_id,
            "nominal energy capacity (kWh) is required to size the pack; no silent default permitted",
        )?;
        let cfg = BatteryConfig {
            backed_buses: None,
            equipment_id: None,
            zone_id: None,
            capacity_j,
            max_charge_w: rated_power_w,
            max_discharge_w: rated_power_w,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: None,
            self_discharge_pct_per_day: None,
            min_soc: None,
            max_soc: None,
            initial_soc: None,
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: child_f64(battery, &ROUND_TRIP_EFFICIENCY)?.map(f64::sqrt),
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            der_1547: None,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let mut spec = build_typed_spec("Battery".to_string(), FuelType::Electric, cfg, defaults)?;
        spec.system_id = battery_id_opt;
        specs.push(spec);
    }
    Ok(())
}

/// The required energy of a child `<Value>`/`<Units>` element: absence is a
/// [`HpxmlError::MissingField`], a present but unusable declaration an
/// [`HpxmlError::InvalidField`] naming the received value.
fn required_energy_j(
    node: &XmlNode,
    element: &'static HpxmlElement,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
    missing_reason: &'static str,
) -> std::result::Result<f64, HpxmlError> {
    // Annual-energy units belong to usage fields, not a battery's nominal
    // energy capacity. Reject them at this capacity boundary while leaving
    // the generic energy reader's annual-unit support intact.
    for declaration in node.children_named(element) {
        let Some(units) = child_text(declaration, &UNITS) else {
            continue;
        };
        if matches!(
            units.to_ascii_lowercase().as_str(),
            "kwh/year" | "kwh/yr" | "wh/year" | "wh/yr" | "therm/year" | "therm/yr"
        ) {
            return Err(HpxmlError::InvalidField {
                path,
                system_kind,
                system_id: system_id.to_string(),
                value_received: units,
                reason: "nominal capacity is energy, not energy per year".into(),
            });
        }
    }
    match child_energy_j(node, element) {
        Ok(Some(joules)) => Ok(joules),
        Ok(None) => Err(HpxmlError::MissingField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            reason: missing_reason,
        }),
        Err(err) => Err(HpxmlError::InvalidField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            value_received: err.value_received,
            reason: err.reason.into(),
        }),
    }
}

/// The shared AC EVSE envelope's error reason, formatting
/// [`EV_AC_MAX_CHARGING_POWER_W`] so the message cannot drift from the
/// constant it enforces.
fn ac_envelope_reason(prefix: &str) -> Cow<'static, str> {
    Cow::Owned(format!(
        "{prefix} the model-supported AC EVSE envelope of {EV_AC_MAX_CHARGING_POWER_W} W"
    ))
}

/// An optional positive, finite child value, rejected at the boundary with
/// a structured [`HpxmlError::InvalidField`] naming the field and value.
fn optional_positive_f64(
    node: &XmlNode,
    element: &'static HpxmlElement,
    path: &'static str,
    system_id: &str,
) -> std::result::Result<Option<f64>, HpxmlError> {
    let Some(child) = node.child(element) else {
        return Ok(None);
    };
    let received = child.text.trim();
    let value = parse_trimmed_f64(received).filter(|value| value.is_finite() && *value > 0.0);
    let Some(value) = value else {
        return Err(HpxmlError::InvalidField {
            path,
            system_kind: "EV",
            system_id: system_id.to_string(),
            value_received: received.to_string(),
            reason: "the value must be a finite number greater than 0".into(),
        });
    };
    Ok(Some(value))
}

/// The EPA gasoline gallon-equivalent energy used to convert an `mpge`
/// figure to kWh/mi: 33.705 kWh per US gallon, matching OpenStudio-HPXML
/// (`HPXMLtoOpenStudio/resources/vehicle.rb`, `Vehicle.apply_electric_vehicle`).
const KWH_PER_GALLON_GASOLINE_EQUIVALENT: f64 = 33.705;

/// One vehicle linked to an `ElectricVehicleCharger` through
/// `ConnectedCharger/@idref`: the data the EV model consumes plus the
/// published vehicle fields HPXML carries that HARES does not yet model.
struct LinkedVehicle {
    capacity_j: f64,
    fuel_economy_j_per_m: Option<f64>,
    /// Names of present vehicle fields HARES does not model, warned once on
    /// the modeled charger so a valid ResStock document still resolves.
    unmodeled_fields: Vec<&'static str>,
}

/// Read a vehicle's `<FuelEconomyCombined>` in the HPXML 4.0 electric units
/// (`kWh/mile`, `mile/kWh`, `mpge`) and convert it to J/m. Absent is
/// `Ok(None)`; a present but unusable declaration (missing or unknown unit,
/// missing or non-numeric value, or a non-positive/non-finite result) fails
/// closed rather than silently falling back to the default.
fn vehicle_fuel_economy_j_per_m(
    vehicle: &XmlNode,
    vehicle_id: &str,
) -> std::result::Result<Option<f64>, HpxmlError> {
    let Some(combined) = vehicle.child(&FUEL_ECONOMY_COMBINED) else {
        return Ok(None);
    };
    let invalid = |value_received: String, reason: Cow<'static, str>| HpxmlError::InvalidField {
        path: "Vehicle/FuelEconomyCombined",
        system_kind: "EV",
        system_id: vehicle_id.to_string(),
        value_received,
        reason,
    };
    let units = combined
        .child(&UNITS)
        .map(|node| node.text.trim().to_string())
        .filter(|units| !units.is_empty())
        .ok_or_else(|| {
            invalid(
                String::new(),
                "FuelEconomyCombined requires a <Units> value".into(),
            )
        })?;
    let value_text = combined
        .child(&VALUE)
        .map(|node| node.text.trim().to_string())
        .unwrap_or_default();
    let value = parse_trimmed_f64(&value_text)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| {
            invalid(
                value_text.clone(),
                "FuelEconomyCombined <Value> must be a finite number greater than 0".into(),
            )
        })?;
    let kwh_per_mile = match units.to_ascii_lowercase().as_str() {
        "kwh/mile" => value,
        "mile/kwh" => 1.0 / value,
        "mpge" => KWH_PER_GALLON_GASOLINE_EQUIVALENT / value,
        _ => {
            return Err(invalid(
                format!("{value} {units}"),
                format!(
                    "FuelEconomyCombined unit '{units}' is not a supported HPXML electric \
                     unit; use kWh/mile, mile/kWh or mpge"
                )
                .into(),
            ));
        }
    };
    let j_per_m = uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(kwh_per_mile)
        .get::<uom::si::energy::joule>()
        / uom::si::f64::Length::new::<uom::si::length::mile>(1.0).get::<uom::si::length::meter>();
    if !j_per_m.is_finite() || j_per_m <= 0.0 {
        return Err(invalid(
            format!("{value} {units}"),
            "FuelEconomyCombined must convert to a finite, positive fuel economy".into(),
        ));
    }
    Ok(Some(j_per_m))
}

pub(super) fn resolve_ev(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let chargers = details.path(&[&SYSTEMS, &ELECTRIC_VEHICLE_CHARGERS]);

    // Every declared charger ID, including a charger marked `<Type>not
    // present</Type>` (a known-absent charger still resolves its vehicle's
    // idref). A vehicle's ConnectedCharger/@idref must name one of these;
    // an absent `<ElectricVehicleChargers>` container leaves the set empty.
    let mut declared_charger_ids = HashSet::new();
    for charger in chargers
        .into_iter()
        .flat_map(|node| node.children_named(&ELECTRIC_VEHICLE_CHARGER))
    {
        if let Some(charger_id) = element_id(charger)
            && !declared_charger_ids.insert(charger_id.clone())
        {
            return Err(HpxmlError::InvalidField {
                path: "ElectricVehicleCharger/SystemIdentifier",
                system_kind: "EV",
                system_id: charger_id.clone(),
                value_received: charger_id,
                reason: "charger SystemIdentifier IDs must be unique; a duplicate ID makes \
                         every ConnectedCharger reference to it ambiguous and could simulate \
                         one vehicle more than once"
                    .into(),
            });
        }
    }

    // Published HPXML links a charger to its vehicle through the vehicle's
    // ConnectedCharger/@idref; index each linked vehicle's pack capacity by
    // the charger it names (mirroring resolve_pv's AttachedToInverter/@idref).
    let mut linked_vehicle_by_charger: HashMap<String, LinkedVehicle> = HashMap::new();
    if let Some(vehicles) = details.path(&[&SYSTEMS, &VEHICLES]) {
        for vehicle in vehicles.children_named(&VEHICLE) {
            let Some(vehicle_type) = vehicle.child(&VEHICLE_TYPE) else {
                continue;
            };
            let vehicle_id = element_id(vehicle).unwrap_or_else(|| "unknown".to_string());
            for kind in [&BATTERY_ELECTRIC_VEHICLE, &PLUG_IN_HYBRID_ELECTRIC_VEHICLE] {
                let Some(electric_vehicle) = vehicle_type.child(kind) else {
                    continue;
                };
                // A vehicle with no ConnectedCharger is skipped; a present
                // ConnectedCharger is a required link that must resolve to a
                // declared charger (missing, empty, and unmatched idrefs all
                // fail closed rather than silently dropping the vehicle).
                let Some(connected_charger) = electric_vehicle.child(&CONNECTED_CHARGER) else {
                    continue;
                };
                let idref = connected_charger.attrs.get("idref");
                let Some(charger_id) = idref
                    .map(|id| id.trim())
                    .filter(|id| !id.is_empty() && declared_charger_ids.contains(*id))
                    .map(str::to_string)
                else {
                    return Err(HpxmlError::InvalidField {
                        path: "Vehicle/VehicleType/ConnectedCharger",
                        system_kind: "EV",
                        system_id: vehicle_id,
                        value_received: idref.cloned().unwrap_or_default(),
                        reason: "the ConnectedCharger idref must name a declared \
                                 ElectricVehicleCharger; no vehicle is simulated \
                                 without a matching charger"
                            .into(),
                    });
                };
                let (battery_path, capacity_path) = if kind.name
                    == PLUG_IN_HYBRID_ELECTRIC_VEHICLE.name
                {
                    (
                        "Vehicle/VehicleType/PlugInHybridElectricVehicle/Battery",
                        "Vehicle/VehicleType/PlugInHybridElectricVehicle/Battery/NominalCapacity",
                    )
                } else {
                    (
                        "Vehicle/VehicleType/BatteryElectricVehicle/Battery",
                        "Vehicle/VehicleType/BatteryElectricVehicle/Battery/NominalCapacity",
                    )
                };
                let Some(battery) = electric_vehicle.path(&[&BATTERY]) else {
                    return Err(HpxmlError::MissingField {
                        path: battery_path,
                        system_kind: "EV",
                        system_id: vehicle_id,
                        reason: "a vehicle battery declaration is required to simulate \
                                 charging sessions; no silent default permitted",
                    });
                };
                let capacity_j = required_energy_j(
                    battery,
                    &NOMINAL_CAPACITY,
                    capacity_path,
                    "EV",
                    &vehicle_id,
                    "vehicle battery energy capacity (kWh) is required to simulate \
                     charging sessions; no silent default permitted",
                )?;
                let mut unmodeled_fields = Vec::new();
                for (element, name) in [
                    (&MILES_DRIVEN_PER_YEAR, "MilesDrivenPerYear"),
                    (&HOURS_DRIVEN_PER_WEEK, "HoursDrivenPerWeek"),
                    (&FUEL_ECONOMY_CITY, "FuelEconomyCity"),
                    (&FUEL_ECONOMY_HIGHWAY, "FuelEconomyHighway"),
                ] {
                    if vehicle.child(element).is_some() {
                        unmodeled_fields.push(name);
                    }
                }
                if electric_vehicle.child(&FRACTION_CHARGED_LOCATION).is_some() {
                    unmodeled_fields.push("FractionChargedLocation");
                }
                let linked = LinkedVehicle {
                    capacity_j,
                    fuel_economy_j_per_m: vehicle_fuel_economy_j_per_m(vehicle, &vehicle_id)?,
                    unmodeled_fields,
                };
                if linked_vehicle_by_charger
                    .insert(charger_id.clone(), linked)
                    .is_some()
                {
                    return Err(HpxmlError::InvalidField {
                        path: "Vehicle/VehicleType/ConnectedCharger",
                        system_kind: "EV",
                        system_id: vehicle_id,
                        value_received: charger_id,
                        reason: "multiple vehicles reference this charger; HARES models one \
                                 vehicle per charger, so assign each simulated vehicle its own \
                                 charger"
                            .into(),
                    });
                }
            }
        }
    }

    // The vehicle pass above already validated every ConnectedCharger idref
    // against `declared_charger_ids`; with no charger container there is no
    // charger left to resolve.
    let Some(chargers) = chargers else {
        return Ok(());
    };
    for charger in chargers.children_named(&ELECTRIC_VEHICLE_CHARGER) {
        let charger_id_opt = element_id(charger);
        let charger_id = charger_id_opt
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        // Published HPXML's explicit-absence marker: a charger declared not
        // to be present is skipped rather than modelled.
        if child_text(charger, &TYPE).is_some_and(|kind| kind.eq_ignore_ascii_case("not present")) {
            continue;
        }
        // A present ChargingLevel is validated before anything else, at the
        // untrusted boundary through the shared parser rather than forwarded
        // for equipment initialization to reject later: an unrecognised
        // spelling must fail here, and published HPXML's integer 3 is valid
        // DC fast charging that HARES does not model, not an unknown
        // spelling. Validating it first makes a Level-3 DC charger report
        // the unmodeled-DC diagnostic regardless of any other field it
        // omits.
        let charging_level = child_text(charger, &CHARGING_LEVEL);
        if let Some(level) = charging_level.as_deref() {
            if level.trim() == "3" {
                return Err(HpxmlError::InvalidField {
                    path: "ElectricVehicleCharger/ChargingLevel",
                    system_kind: "EV",
                    system_id: charger_id,
                    value_received: level.to_string(),
                    reason: "ChargingLevel 3 is valid HPXML DC fast charging, which \
                             HARES does not model; model AC Level 1 or Level 2"
                        .into(),
                });
            }
            if parse_charging_level(level).is_err() {
                return Err(HpxmlError::InvalidField {
                    path: "ElectricVehicleCharger/ChargingLevel",
                    system_kind: "EV",
                    system_id: charger_id,
                    value_received: level.to_string(),
                    reason: "unknown charging level; expected L1, Level 1, 1, L2, Level 2 or 2 \
                             (case/whitespace/underscore-insensitive)"
                        .into(),
                });
            }
        }
        // The pack capacity comes from the vehicle that names this charger
        // through ConnectedCharger/@idref. The vehicle pass above already
        // rejected every linked vehicle missing a battery or its kWh
        // capacity, so reaching here without a capacity means no vehicle
        // links to this charger at all.
        let linked = charger_id_opt
            .as_ref()
            .and_then(|id| linked_vehicle_by_charger.get(id))
            .ok_or_else(|| HpxmlError::MissingField {
                path: "Vehicle/VehicleType/ConnectedCharger",
                system_kind: "EV",
                system_id: charger_id.clone(),
                reason: "no Vehicle links to this charger through \
                         ConnectedCharger/@idref; a linked vehicle's battery \
                         energy capacity (kWh) is required to simulate charging \
                         sessions, and no silent default is permitted",
            })?;

        // Published ChargingPower is already in watts: no unit conversion.
        let power_node =
            charger
                .child(&CHARGING_POWER)
                .ok_or_else(|| HpxmlError::MissingField {
                    path: "ElectricVehicleCharger/ChargingPower",
                    system_kind: "EV",
                    system_id: charger_id.clone(),
                    reason: "maximum charging power (W) is required to size the EVSE; \
                         no silent default permitted",
                })?;
        let received = power_node.text.trim();
        let Some(max_charging_power_w) = parse_trimmed_f64(received) else {
            return Err(HpxmlError::InvalidField {
                path: "ElectricVehicleCharger/ChargingPower",
                system_kind: "EV",
                system_id: charger_id,
                value_received: received.to_string(),
                reason: ac_envelope_reason(
                    "maximum charging power (W) must be a finite number within",
                ),
            });
        };
        // The shared AC envelope is the single source of truth for the
        // accepted range; a rating above it is outside the modelled AC
        // charging range and would size an EVSE the vehicle can never draw.
        if !(max_charging_power_w.is_finite()
            && max_charging_power_w > 0.0
            && max_charging_power_w <= EV_AC_MAX_CHARGING_POWER_W)
        {
            return Err(HpxmlError::InvalidField {
                path: "ElectricVehicleCharger/ChargingPower",
                system_kind: "EV",
                system_id: charger_id,
                value_received: format!("{max_charging_power_w} W"),
                reason: ac_envelope_reason(
                    "maximum charging power must be finite, > 0 and at most",
                ),
            });
        }
        // The L1 circuit fields are read and validated at the boundary: a
        // present but unusable value must not reach equipment init, and an
        // Amperage with no voltage has no implicit 120 V default.
        let l1_current_a = optional_positive_f64(
            charger,
            &AMPERAGE,
            "ElectricVehicleCharger/Amperage",
            &charger_id,
        )?;
        let l1_voltage_v = optional_positive_f64(
            charger,
            &AC_POWER_SOURCE_VOLTAGE,
            "ElectricVehicleCharger/ACPowerSourceVoltage",
            &charger_id,
        )?;
        if l1_current_a.is_some() && l1_voltage_v.is_none() {
            return Err(HpxmlError::MissingField {
                path: "ElectricVehicleCharger/ACPowerSourceVoltage",
                system_kind: "EV",
                system_id: charger_id,
                reason: "Amperage requires the AC power source voltage to size the L1 \
                         circuit; no implicit 120 V default",
            });
        }
        if let (Some(current_a), Some(voltage_v)) = (l1_current_a, l1_voltage_v) {
            let circuit_w = current_a * voltage_v;
            if !(circuit_w.is_finite() && circuit_w <= EV_AC_MAX_CHARGING_POWER_W) {
                return Err(HpxmlError::InvalidField {
                    path: "ElectricVehicleCharger/Amperage",
                    system_kind: "EV",
                    system_id: charger_id,
                    value_received: format!("{current_a} A at {voltage_v} V"),
                    reason: ac_envelope_reason("the AC circuit must be at most"),
                });
            }
        }
        let cfg = EvConfig {
            equipment_id: None,
            capacity_j: linked.capacity_j,
            charging_level,
            max_charging_power_w,
            charging_efficiency: None,
            l1_current_a,
            l1_voltage_v,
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
            fuel_economy_j_per_m: linked.fuel_economy_j_per_m,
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
        let mut spec = build_typed_spec("EV".to_string(), FuelType::Electric, cfg, defaults)?;
        spec.system_id = charger_id_opt;
        specs.push(spec);

        // The published vehicle and charger fields HARES does not model are
        // surfaced once per modeled charger: real ResStock documents still
        // resolve, and the modeling boundary is visible instead of silent.
        // A single-charger `<Count>1</Count>` and an explicit zero standby
        // draw are modeled/neutral and need no warning.
        let mut unmodeled = linked.unmodeled_fields.clone();
        if let Some(count) = charger.child(&COUNT)
            && parse_trimmed_f64(count.text.trim()).is_some_and(|count| count > 1.0)
        {
            unmodeled.push("Count");
        }
        if let Some(standby) = charger.child(&STANDBY_POWER)
            && parse_trimmed_f64(standby.text.trim()).is_some_and(|power| power > 0.0)
        {
            unmodeled.push("StandbyPower");
        }
        if !unmodeled.is_empty() {
            warnings.push(Warning::new(
                "hpxml",
                format!(
                    "ElectricVehicleCharger '{charger_id}' carries fields HARES does not \
                     model: {}",
                    unmodeled.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn resolve_generators(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
) -> std::result::Result<(), HpxmlError> {
    let Some(generators) = details.path(&[&SYSTEMS, &EXTENSION, &GENERATORS]) else {
        return Ok(());
    };

    for generator in generators.children_named(&GENERATOR) {
        let gen_id_opt = element_id(generator);
        let generator_id = gen_id_opt.clone().unwrap_or_else(|| "unknown".to_string());
        let fuel = parse_fuel(child_text(generator, &FUEL_TYPE).as_deref())?;
        let annual_output_kwh = child_f64(generator, &ANNUAL_OUTPUTK_WH)?;
        let annual_consumption_kbtu = child_f64(generator, &ANNUAL_CONSUMPTIONK_BTU)?;
        let eta_electric = if let (Some(out_kwh), Some(cons_kbtu)) =
            (annual_output_kwh, annual_consumption_kbtu)
        {
            let cons_kwh = cons_kbtu * KBTU_TO_KWH;
            if cons_kwh > 0.0 {
                Some((out_kwh / cons_kwh).clamp(0.0, 1.0))
            } else {
                None
            }
        } else {
            None
        };

        // ElectricalPowerOutput enters in kW (the document's declared
        // unit) and is converted once, with uom, where it is read.
        let rated_power_w = child_f64(generator, &ELECTRICAL_POWER_OUTPUT)?
            .map(|kw| {
                uom::si::f64::Power::new::<uom::si::power::kilowatt>(kw)
                    .get::<uom::si::power::watt>()
            })
            .ok_or_else(|| {
                HpxmlError::MissingField {
                    path: "Generator/ElectricalPowerOutput",
                    system_kind: "Generator",
                    system_id: generator_id.clone(),
                    reason:
                        "rated electrical output (kW) is required to size the generator; no silent default permitted",
                }
            })?;

        let efficiency_curve_points = defaults.generator_efficiency_curve_points();

        let cfg = GeneratorConfig {
            equipment_id: None,
            zone_id: None,
            fuel_type: Some(fuel),
            rated_power_w,
            eta_electric,
            eta_thermal: None,
            eta_jacket_water: None,
            eta_lube_oil: None,
            eta_exhaust: None,
            efficiency_type: None,
            efficiency_curve_points,
            delta_w_per_s: None,
            capacity_min_w: None,
            grid_import_limit_w: None,
            export_limit_w: None,
            loop_id: None,
            flow_rate_kg_s: None,
            supply_temp_c: None,
            return_temp_c: None,
            inverter_efficiency: None,
            stack_temp_c: None,
            stack_cooler_r0: None,
            stack_cooler_r1: None,
            stack_cooler_r2: None,
            stack_cooler_r3: None,
            stack_nominal_temp_c: None,
            heat_rec_max_temp_c: None,
            no_load_fuel_fraction: None,
            grid_forming: None,
            standby_mode: None,
            parasitic_fraction: None,
        };

        let mut spec = build_typed_spec("Gas Generator".to_string(), fuel, cfg, defaults)?;
        spec.system_id = gen_id_opt;
        specs.push(spec);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::DefaultsStore;
    use crate::hpxml::parse_xml_document;
    use hares_equipment::BatteryConfig;

    #[test]
    fn battery_rated_power_output_watts_reach_typed_config() {
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <Batteries>
                      <Battery>
                        <SystemIdentifier id="bat1"/>
                        <RatedPowerOutput>5000</RatedPowerOutput>
                        <NominalCapacity>
                          <Units>kWh</Units>
                          <Value>13.5</Value>
                        </NominalCapacity>
                      </Battery>
                    </Batteries>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_batteries(details, &defaults, &mut specs).expect("battery resolution must succeed");
        assert_eq!(specs.len(), 1, "expected one battery spec");
        let cfg: BatteryConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("typed_config must be present")
            .typed()
            .expect("must deserialize to BatteryConfig");
        assert!(
            (cfg.max_charge_w - 5000.0).abs() < 1e-9,
            "RatedPowerOutput=5000 W must parse as max_charge_w=5000 W, got {}",
            cfg.max_charge_w
        );
    }

    /// A malformed generator annual value fails the resolve with a `Parse`
    /// naming the element and raw text, rather than reading as absent and
    /// silently dropping the generator's efficiency.
    #[test]
    fn generator_malformed_annual_value_fails_closed() {
        let xml = r#"
            <HPXML><Building><BuildingDetails><Systems><extension><Generators>
              <Generator>
                <SystemIdentifier id="gen1"/>
                <FuelType>natural gas</FuelType>
                <AnnualOutputkWh>abc</AnnualOutputkWh>
                <ElectricalPowerOutput>5000</ElectricalPowerOutput>
              </Generator>
            </Generators></extension></Systems></BuildingDetails></Building></HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let err = resolve_generators(details, &DefaultsStore::empty(), &mut specs)
            .expect_err("a malformed annual generator value must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("AnnualOutputkWh") && message.contains("abc"),
            "the error must name the element and raw text, got: {message}"
        );
    }

    /// Resolve one published HPXML `ElectricVehicleCharger` with the given
    /// `ChargingPower` (W) and optional `ChargingLevel` spelling, linked to
    /// an 80 kWh `BatteryElectricVehicle`.
    fn resolve_one_ev(
        charging_power_w: &str,
        charging_level: Option<&str>,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        resolve_published_hpxml_charger(charging_level.unwrap_or("2"), charging_power_w, "80", "")
    }

    fn ev_typed_config(specs: &[EquipmentSpec]) -> EvConfig {
        specs[0]
            .typed_config
            .as_ref()
            .expect("typed_config must be present")
            .typed()
            .expect("must deserialize to EvConfig")
    }

    fn resolve_ev_systems(
        systems_xml: &str,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        let xml = format!(
            "<HPXML><Building><BuildingDetails>{systems_xml}</BuildingDetails></Building></HPXML>"
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        resolve_ev(
            details,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )?;
        Ok(specs)
    }

    /// A three-phase 22 kW AC EVSE and the envelope boundary 43.65 kW are
    /// valid AC ratings and reach the typed config at their exact watt
    /// values, unclamped by any level-specific band.
    #[test]
    fn ev_accepts_22kw_and_envelope_boundary_at_exact_watts() {
        for (watts, expected_w) in [("22000", 22_000.0), ("43650", 43_650.0)] {
            let specs = resolve_one_ev(watts, Some("Level 2"))
                .unwrap_or_else(|e| panic!("{watts} W is a valid AC rating, got {e}"));
            let cfg = ev_typed_config(&specs);
            assert!(
                (cfg.max_charging_power_w - expected_w).abs() < 1e-9,
                "{watts} W must emit {expected_w} W, got {} W",
                cfg.max_charging_power_w
            );
        }
    }

    /// A charging power above the shared AC envelope is rejected with a
    /// structured `InvalidField` naming the field, system, received watt
    /// value and the envelope: DC fast charge power read as AC would
    /// otherwise size an EVSE the vehicle can never draw.
    #[test]
    fn ev_max_charging_power_above_envelope_is_rejected() {
        for watts in ["50000", "11500000"] {
            let err = resolve_one_ev(watts, None)
                .expect_err("a charging power above the AC envelope is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    reason,
                } => {
                    assert_eq!(path, "ElectricVehicleCharger/ChargingPower");
                    assert_eq!(system_kind, "EV");
                    assert_eq!(system_id, "EVCharger1");
                    assert_eq!(value_received, format!("{watts} W"));
                    assert!(
                        reason.contains(&format!("{} W", EV_AC_MAX_CHARGING_POWER_W)),
                        "the reason must name the shared envelope, got: {reason}"
                    );
                }
                other => panic!("expected InvalidField for {watts} W, got {other:?}"),
            }
        }
    }

    /// A non-positive or malformed `ChargingPower` is rejected at the
    /// boundary: a present but invalid value is an `InvalidField`, never a
    /// silent default or a `MissingField` that hides the real problem.
    #[test]
    fn ev_invalid_max_charging_power_is_rejected() {
        for (raw, expected_received) in [
            ("0", "0 W"),
            ("-5", "-5 W"),
            ("NaN", "NaN"),
            ("inf", "inf"),
            ("1e309", "1e309"),
            ("not-a-number", "not-a-number"),
        ] {
            let err = resolve_one_ev(raw, None)
                .expect_err("a non-positive or malformed power is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    reason,
                } => {
                    assert_eq!(path, "ElectricVehicleCharger/ChargingPower");
                    assert_eq!(system_kind, "EV");
                    assert_eq!(system_id, "EVCharger1");
                    assert_eq!(
                        value_received, expected_received,
                        "the error must name the received value for {raw}"
                    );
                    assert!(
                        reason.contains(&format!("{} W", EV_AC_MAX_CHARGING_POWER_W)),
                        "the reason must name the shared envelope for {raw}, got: {reason}"
                    );
                }
                other => panic!("expected InvalidField for {raw}, got {other:?}"),
            }
        }
    }

    /// Every `ChargingLevel` spelling the shared parser accepts is stored
    /// verbatim, and an unknown spelling is rejected with a structured
    /// `InvalidField` naming the field and value rather than reaching
    /// equipment initialization unvalidated.
    #[test]
    fn ev_charging_level_is_validated_at_the_boundary() {
        for spelling in ["L1", "Level 1", "1", "L2", "Level 2", "2"] {
            let specs = resolve_one_ev("7200", Some(spelling))
                .unwrap_or_else(|e| panic!("{spelling} must be accepted, got {e}"));
            assert_eq!(
                ev_typed_config(&specs).charging_level.as_deref(),
                Some(spelling)
            );
        }
        for spelling in ["Level 3", "DC", "fast", ""] {
            let err = resolve_one_ev("7200", Some(spelling))
                .expect_err("an unknown charging level is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "ElectricVehicleCharger/ChargingLevel");
                    assert_eq!(system_id, "EVCharger1");
                    assert_eq!(value_received, spelling);
                }
                other => panic!("expected InvalidField for {spelling}, got {other:?}"),
            }
        }
    }

    /// A charger published HPXML declares `not present` is known absent and
    /// resolves no EV, rather than failing on its missing declaration.
    #[test]
    fn ev_charger_declared_not_present_resolves_no_ev() {
        let specs = resolve_published_hpxml_charger("2", "7200", "80", "<Type>not present</Type>")
            .expect("a not-present charger parses");
        assert!(
            specs.iter().all(|spec| spec.name != "EV"),
            "a charger declared not present must resolve no EV, got {specs:?}"
        );
    }

    /// A plug-in hybrid electric vehicle carries the same
    /// `Battery/NominalCapacity` and `ConnectedCharger` contract as a
    /// battery electric vehicle and resolves its charger identically.
    #[test]
    fn ev_plug_in_hybrid_vehicle_resolves_its_charger() {
        let specs =
            resolve_published_hpxml_vehicle("PlugInHybridElectricVehicle", "2", "7200", "40", "")
                .expect("a plug-in hybrid vehicle's charger must resolve");
        let cfg = ev_typed_config(&specs);
        assert!((cfg.capacity_j - 40.0 * 3.6e6).abs() < 1e-3);
        assert!((cfg.max_charging_power_w - 7200.0).abs() < 1e-9);
    }

    #[test]
    fn ev_plug_in_hybrid_capacity_error_names_its_actual_path() {
        let err = resolve_published_hpxml_vehicle(
            "PlugInHybridElectricVehicle",
            "2",
            "7200",
            "not-a-number",
            "",
        )
        .expect_err("a malformed plug-in hybrid capacity is rejected");
        match err {
            HpxmlError::InvalidField { path, .. } => assert_eq!(
                path,
                "Vehicle/VehicleType/PlugInHybridElectricVehicle/Battery/NominalCapacity"
            ),
            other => panic!("expected InvalidField for the PHEV capacity, got {other:?}"),
        }
    }

    /// Each charger takes its capacity from the vehicle whose
    /// `ConnectedCharger` names it, not from document order or another
    /// vehicle that happens to declare a pack.
    #[test]
    fn ev_capacities_follow_connected_charger_references() {
        let specs = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="VehicleForSecond"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>40</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="SecondCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
            <Vehicle><SystemIdentifier id="VehicleForFirst"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>80</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="FirstCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
          <ElectricVehicleChargers>
            <ElectricVehicleCharger><SystemIdentifier id="FirstCharger"/>
              <ChargingLevel>2</ChargingLevel><ChargingPower>3600</ChargingPower>
            </ElectricVehicleCharger>
            <ElectricVehicleCharger><SystemIdentifier id="SecondCharger"/>
              <ChargingLevel>2</ChargingLevel><ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger>
          </ElectricVehicleChargers>
        </Systems>"#,
        )
        .expect("both linked chargers resolve");

        assert_eq!(specs.len(), 2);
        for spec in &specs {
            let cfg = ev_typed_config(std::slice::from_ref(spec));
            let expected_kwh = match spec.system_id.as_deref() {
                Some("FirstCharger") => 80.0,
                Some("SecondCharger") => 40.0,
                other => panic!("unexpected charger {other:?}"),
            };
            assert!(
                (cfg.capacity_j - expected_kwh * 3.6e6).abs() < 1e-3,
                "{} received another vehicle's capacity",
                spec.system_id.as_deref().unwrap_or("unknown")
            );
        }
    }

    /// A shared charger cannot size one simulated EV from whichever linked
    /// vehicle happened to appear first. The unsupported multiplicity fails
    /// at the document boundary instead of silently dropping the other pack.
    #[test]
    fn ev_rejects_multiple_vehicles_linked_to_one_charger() {
        let err = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="FirstVehicle"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>40</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="SharedCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
            <Vehicle><SystemIdentifier id="SecondVehicle"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>80</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="SharedCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
          <ElectricVehicleChargers>
            <ElectricVehicleCharger><SystemIdentifier id="SharedCharger"/>
              <ChargingLevel>2</ChargingLevel><ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger>
          </ElectricVehicleChargers>
        </Systems>"#,
        )
        .expect_err("two vehicles sharing one charger are ambiguous to the one-vehicle model");

        match err {
            HpxmlError::InvalidField {
                path,
                system_id,
                value_received,
                reason,
                ..
            } => {
                assert_eq!(path, "Vehicle/VehicleType/ConnectedCharger");
                assert_eq!(system_id, "SecondVehicle");
                assert_eq!(value_received, "SharedCharger");
                assert!(
                    reason.contains("one vehicle per charger"),
                    "the error names the unsupported multiplicity, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for the shared charger, got {other:?}"),
        }
    }

    /// A present but unusable vehicle battery capacity is an `InvalidField`
    /// naming the received value, not a `MissingField` that hides it.
    #[test]
    fn ev_present_but_unusable_capacity_is_an_invalid_field() {
        for capacity in ["not-a-number", "0", "-5"] {
            let err = resolve_published_hpxml_charger("2", "7200", capacity, "")
                .expect_err("a present but unusable capacity is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    value_received,
                    ..
                } => {
                    assert_eq!(
                        path,
                        "Vehicle/VehicleType/BatteryElectricVehicle/Battery/NominalCapacity"
                    );
                    assert_eq!(value_received, capacity);
                }
                other => panic!("expected InvalidField for capacity {capacity}, got {other:?}"),
            }
        }
    }

    /// A charger no vehicle links to via `ConnectedCharger/@idref` fails
    /// loudly naming the absent vehicle-to-charger link (never blaming a
    /// nonexistent linked vehicle's battery capacity).
    #[test]
    fn ev_charger_without_linked_vehicle_is_a_missing_field() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building><BuildingDetails>
            <BuildingSummary>
              <Site><SiteType>suburban</SiteType><Latitude>40.0</Latitude><Longitude>-105.0</Longitude></Site>
              <BuildingConstruction>
                <ConditionedFloorArea>1500</ConditionedFloorArea>
                <ConditionedBuildingVolume units="ft3">12000</ConditionedBuildingVolume>
                <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                <NumberofBedrooms>3</NumberofBedrooms>
              </BuildingConstruction>
            </BuildingSummary>
            <Enclosure><Walls/></Enclosure>
            <Systems><ElectricVehicleChargers><ElectricVehicleCharger>
              <SystemIdentifier id="EVCharger1"/>
              <ChargingLevel>2</ChargingLevel>
              <ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger></ElectricVehicleChargers></Systems>
          </BuildingDetails></Building>
        </HPXML>"#;
        let err = resolve_published_hpxml_xml(xml)
            .expect_err("a charger with no linked vehicle is rejected");
        match err {
            HpxmlError::MissingField {
                path,
                system_kind,
                system_id,
                reason,
            } => {
                assert_eq!(path, "Vehicle/VehicleType/ConnectedCharger");
                assert_eq!(system_kind, "EV");
                assert_eq!(system_id, "EVCharger1");
                assert!(
                    reason.contains("ConnectedCharger")
                        && reason.to_ascii_lowercase().contains("vehicle"),
                    "reason must explain that no Vehicle/ConnectedCharger links to this charger, \
                     got: {reason}"
                );
                assert!(
                    !reason.contains("linked vehicle declares no battery"),
                    "reason must not blame a nonexistent linked vehicle's battery, got: {reason}"
                );
            }
            other => panic!("expected MissingField, got {other:?}"),
        }
    }

    /// A present but malformed or non-positive `Amperage` or
    /// `ACPowerSourceVoltage` is an `InvalidField` at the boundary, and an
    /// `Amperage` with no `ACPowerSourceVoltage` is a `MissingField`: the L1
    /// circuit has no implicit voltage default.
    #[test]
    fn ev_l1_circuit_fields_are_validated_at_the_boundary() {
        for (extra, expected_path, expected_value) in [
            (
                "<Amperage>not-a-number</Amperage><ACPowerSourceVoltage>120</ACPowerSourceVoltage>",
                "ElectricVehicleCharger/Amperage",
                "not-a-number",
            ),
            (
                "<Amperage>0</Amperage><ACPowerSourceVoltage>120</ACPowerSourceVoltage>",
                "ElectricVehicleCharger/Amperage",
                "0",
            ),
            (
                "<Amperage>12</Amperage><ACPowerSourceVoltage>-120</ACPowerSourceVoltage>",
                "ElectricVehicleCharger/ACPowerSourceVoltage",
                "-120",
            ),
        ] {
            let err = resolve_published_hpxml_charger("1", "1440", "80", extra)
                .expect_err("a present but unusable L1 field is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, expected_path);
                    assert_eq!(value_received, expected_value);
                }
                other => panic!("expected InvalidField for {extra}, got {other:?}"),
            }
        }

        let unpaired =
            resolve_published_hpxml_charger("1", "1440", "80", "<Amperage>12</Amperage>")
                .expect_err("Amperage without a voltage is rejected");
        assert!(
            matches!(
                unpaired,
                HpxmlError::MissingField {
                    path: "ElectricVehicleCharger/ACPowerSourceVoltage",
                    ..
                }
            ),
            "expected MissingField for the missing voltage, got {unpaired:?}"
        );
    }

    /// An L1 circuit whose `Amperage * ACPowerSourceVoltage` exceeds the
    /// shared AC envelope is rejected, naming the field and the envelope.
    #[test]
    fn ev_l1_circuit_above_envelope_is_rejected() {
        let err = resolve_published_hpxml_charger(
            "2",
            "7200",
            "80",
            "<Amperage>100</Amperage><ACPowerSourceVoltage>480</ACPowerSourceVoltage>",
        )
        .expect_err("an L1 circuit above the AC envelope is rejected");
        match err {
            HpxmlError::InvalidField {
                path,
                value_received,
                reason,
                ..
            } => {
                assert_eq!(path, "ElectricVehicleCharger/Amperage");
                assert_eq!(value_received, "100 A at 480 V");
                assert!(
                    reason.contains(&format!("{} W", EV_AC_MAX_CHARGING_POWER_W)),
                    "the reason must name the shared envelope, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for the L1 circuit, got {other:?}"),
        }
    }

    /// A stationary battery whose `NominalCapacity` is present but unusable
    /// is an `InvalidField`, not a `MissingField`: the shared energy reader
    /// distinguishes the two at its owning helper.
    #[test]
    fn battery_present_but_unusable_capacity_is_an_invalid_field() {
        for capacity in ["not-a-number", "0", "-5"] {
            let xml = format!(
                r#"<HPXML><Building><BuildingDetails><Systems><Batteries>
                  <Battery><SystemIdentifier id="bat1"/>
                    <RatedPowerOutput>5000</RatedPowerOutput>
                    <NominalCapacity><Units>kWh</Units><Value>{capacity}</Value></NominalCapacity>
                  </Battery></Batteries></Systems></BuildingDetails></Building></HPXML>"#
            );
            let root = parse_xml_document(&xml).expect("XML must parse");
            let details = root
                .path(&[&BUILDING, &BUILDING_DETAILS])
                .expect("details must exist");
            let mut specs = Vec::new();
            let err = resolve_batteries(details, &DefaultsStore::empty(), &mut specs)
                .expect_err("a present but unusable capacity is rejected");
            match err {
                HpxmlError::InvalidField {
                    path,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "Battery/NominalCapacity");
                    assert_eq!(value_received, capacity);
                }
                other => panic!("expected InvalidField for capacity {capacity}, got {other:?}"),
            }
        }
    }

    /// Resolve the published HPXML pipeline for one charger linked to a
    /// `BatteryElectricVehicle` whose `Battery/NominalCapacity` is
    /// `capacity_kwh`, with `extra_charger_elements` spliced before
    /// `ChargingPower`.
    fn resolve_published_hpxml_charger(
        charging_level: &str,
        charging_power_w: &str,
        capacity_kwh: &str,
        extra_charger_elements: &str,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        resolve_published_hpxml_vehicle(
            "BatteryElectricVehicle",
            charging_level,
            charging_power_w,
            capacity_kwh,
            extra_charger_elements,
        )
    }

    /// As [`resolve_published_hpxml_charger`], for an arbitrary published
    /// vehicle type (`BatteryElectricVehicle` or
    /// `PlugInHybridElectricVehicle`).
    fn resolve_published_hpxml_vehicle(
        vehicle_kind: &str,
        charging_level: &str,
        charging_power_w: &str,
        capacity_kwh: &str,
        extra_charger_elements: &str,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        let xml = format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site>
                      <SiteType>suburban</SiteType>
                      <Latitude>40.0</Latitude>
                      <Longitude>-105.0</Longitude>
                    </Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1500</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">12000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls/></Enclosure>
                  <Systems>
                    <Vehicles>
                      <Vehicle>
                        <SystemIdentifier id="Vehicle1"/>
                        <VehicleType>
                          <{vehicle_kind}>
                            <Battery>
                              <NominalCapacity>
                                <Units>kWh</Units>
                                <Value>{capacity_kwh}</Value>
                              </NominalCapacity>
                            </Battery>
                            <ConnectedCharger idref="EVCharger1"/>
                          </{vehicle_kind}>
                        </VehicleType>
                      </Vehicle>
                    </Vehicles>
                    <ElectricVehicleChargers>
                      <ElectricVehicleCharger>
                        <SystemIdentifier id="EVCharger1"/>
                        <ChargingLevel>{charging_level}</ChargingLevel>
                        {extra_charger_elements}
                        <ChargingPower>{charging_power_w}</ChargingPower>
                      </ElectricVehicleCharger>
                    </ElectricVehicleChargers>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>"#
        );
        resolve_published_hpxml_xml(&xml)
    }

    /// Parse `xml` and resolve its equipment through the public HPXML
    /// pipeline.
    fn resolve_published_hpxml_xml(
        xml: &str,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        let building = crate::hpxml::parse_hpxml_str(xml).expect("HPXML must parse");
        crate::hpxml::equipment::resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
    }

    /// A published HPXML `ElectricVehicleCharger` resolves `ChargingPower`
    /// directly in watts, obtains pack capacity from the linked vehicle's
    /// `Battery/NominalCapacity`, and populates L1 circuit fields from
    /// `Amperage` and `ACPowerSourceVoltage`.
    #[test]
    fn published_hpxml_ev_charger_resolves_watts_capacity_and_l1_circuit() {
        let specs = resolve_published_hpxml_charger(
            "1",
            "1440.0",
            "66.88",
            "<ACPowerSourceVoltage>120.0</ACPowerSourceVoltage><Amperage>12.0</Amperage>",
        )
        .expect("conformant HPXML EV charger must resolve");
        let ev_specs: Vec<&EquipmentSpec> = specs.iter().filter(|s| s.name == "EV").collect();
        assert_eq!(
            ev_specs.len(),
            1,
            "expected one resolved EV spec from published HPXML ElectricVehicleCharger, got {ev_specs:?}"
        );
        let cfg: EvConfig = ev_specs[0]
            .typed_config
            .as_ref()
            .expect("typed_config must be present")
            .typed()
            .expect("must deserialize to EvConfig");
        assert!(
            (cfg.max_charging_power_w - 1440.0).abs() < 1e-9,
            "ChargingPower is already in watts; expected 1440.0 W, got {} W",
            cfg.max_charging_power_w
        );
        let expected_capacity_j = 66.88 * 3.6e6;
        assert!(
            (cfg.capacity_j - expected_capacity_j).abs() < 1e-3,
            "expected pack capacity {expected_capacity_j} J from Vehicles/.../NominalCapacity, got {} J",
            cfg.capacity_j
        );
        assert_eq!(
            cfg.charging_level
                .as_deref()
                .map(parse_charging_level)
                .transpose()
                .expect("resolved charging_level must parse"),
            Some(hares_types::ChargingLevel::L1),
            "ChargingLevel=1 must resolve to L1"
        );
        assert_eq!(cfg.l1_current_a, Some(12.0));
        assert_eq!(cfg.l1_voltage_v, Some(120.0));
    }

    /// The committed ResStock declarations resolve through the real document
    /// parser with their published watt ratings, linked pack capacities, and
    /// linked `FuelEconomyCombined`; the vehicle fields HARES does not model
    /// are surfaced as structured `hpxml` warnings rather than dropped.
    #[test]
    fn committed_resstock_ev_chargers_resolve_with_linked_capacities() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (building_id, power_w, capacity_kwh, fuel_economy_kwh_per_mi, expected_level) in [
            (
                "bldg0176775",
                5690.0,
                79.29,
                0.22002,
                hares_types::ChargingLevel::L2,
            ),
            (
                "bldg0442669",
                1600.0,
                66.88,
                0.267513,
                hares_types::ChargingLevel::L1,
            ),
        ] {
            let path = root.join(format!(
                "tests/fixtures/resstock/2025.1/{building_id}/home.xml"
            ));
            let xml = std::fs::read_to_string(&path).expect("ResStock HPXML reads");
            let building = crate::hpxml::parse_hpxml_str(&xml).expect("ResStock HPXML parses");
            let mut specs = Vec::new();
            let mut warnings = Vec::new();
            resolve_ev(
                &building.details_xml,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the committed EV charger resolves");

            assert_eq!(specs.len(), 1, "{building_id} declares one charger");
            assert_eq!(specs[0].system_id.as_deref(), Some("EVCharger1"));
            let cfg = ev_typed_config(&specs);
            assert_eq!(cfg.max_charging_power_w, power_w, "{building_id}");
            assert!(
                (cfg.capacity_j - capacity_kwh * 3.6e6).abs() < 1e-3,
                "{building_id} links its vehicle's nominal capacity"
            );
            assert_eq!(
                cfg.charging_level
                    .as_deref()
                    .map(parse_charging_level)
                    .transpose()
                    .expect("the committed charging level parses"),
                Some(expected_level),
                "{building_id}"
            );
            let expected_j_per_m = uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(
                fuel_economy_kwh_per_mi,
            )
            .get::<uom::si::energy::joule>()
                / uom::si::f64::Length::new::<uom::si::length::mile>(1.0)
                    .get::<uom::si::length::meter>();
            let actual_j_per_m = cfg
                .fuel_economy_j_per_m
                .expect("{building_id} links its vehicle's FuelEconomyCombined");
            assert!(
                (actual_j_per_m - expected_j_per_m).abs() < 1e-6,
                "{building_id} maps FuelEconomyCombined to J/m, got {actual_j_per_m}"
            );

            let hpxml_warnings: Vec<&str> = warnings
                .iter()
                .filter(|w| w.source.as_ref() == "hpxml")
                .map(|w| w.message.as_str())
                .collect();
            for field in [
                "MilesDrivenPerYear",
                "HoursDrivenPerWeek",
                "FractionChargedLocation",
            ] {
                assert!(
                    hpxml_warnings.iter().any(|msg| msg.contains(field)),
                    "{building_id} must warn on unmodeled {field}, got: {hpxml_warnings:?}"
                );
            }
        }
    }

    /// Published HPXML validation runs on `ElectricVehicleCharger`: a
    /// `ChargingPower` above `EV_AC_MAX_CHARGING_POWER_W` fails with
    /// `InvalidField` naming the envelope, and valid HPXML `ChargingLevel=3`
    /// fails with `InvalidField` identifying unmodeled DC charging rather
    /// than reporting an unknown spelling.
    #[test]
    fn published_hpxml_ev_charger_rejects_over_envelope_power_and_dc_level_3() {
        let over_err = resolve_published_hpxml_charger("2", "50000.0", "80.0", "")
            .expect_err("50,000 W ChargingPower above the AC envelope must be rejected");
        match over_err {
            HpxmlError::InvalidField {
                system_kind,
                reason,
                ..
            } => {
                assert_eq!(system_kind, "EV");
                assert!(
                    reason.contains(&format!("{} W", EV_AC_MAX_CHARGING_POWER_W)),
                    "over-envelope reason must name the shared AC envelope, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for 50,000 W ChargingPower, got {other:?}"),
        }

        let dc_err = resolve_published_hpxml_charger("3", "7200.0", "80.0", "")
            .expect_err("valid HPXML ChargingLevel=3 must be rejected as unmodeled DC");
        match dc_err {
            HpxmlError::InvalidField {
                system_kind,
                value_received,
                reason,
                ..
            } => {
                assert_eq!(system_kind, "EV");
                assert_eq!(value_received, "3");
                let lower = reason.to_ascii_lowercase();
                assert!(
                    lower.contains("dc"),
                    "ChargingLevel=3 reason must explain unmodeled DC charging, got: {reason}"
                );
                assert!(
                    !lower.contains("unknown"),
                    "ChargingLevel=3 is valid HPXML and must not be reported as unknown, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for ChargingLevel=3, got {other:?}"),
        }
    }

    /// A Level-3 DC charger without ChargingPower must still report the
    /// unmodeled-DC diagnostic rather than complaining about missing power.
    #[test]
    fn ev_level_3_without_charging_power_reports_unmodeled_dc() {
        let err = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="Vehicle1"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>80</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="DCCharger1"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
          <ElectricVehicleChargers>
            <ElectricVehicleCharger><SystemIdentifier id="DCCharger1"/>
              <ChargingLevel>3</ChargingLevel>
            </ElectricVehicleCharger>
          </ElectricVehicleChargers>
        </Systems>"#,
        )
        .expect_err("ChargingLevel=3 without ChargingPower must fail closed");

        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                reason,
            } => {
                assert_eq!(path, "ElectricVehicleCharger/ChargingLevel");
                assert_eq!(system_kind, "EV");
                assert_eq!(system_id, "DCCharger1");
                assert_eq!(value_received, "3");
                assert!(
                    reason.to_ascii_lowercase().contains("dc"),
                    "expected unmodeled DC diagnostic, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for ChargingLevel=3, got {other:?}"),
        }
    }

    /// Duplicate charger identifiers make a vehicle's ConnectedCharger link
    /// ambiguous; they must not instantiate the same vehicle once per copy.
    #[test]
    fn ev_rejects_duplicate_charger_ids() {
        let err = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="Vehicle1"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="SharedCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
          <ElectricVehicleChargers>
            <ElectricVehicleCharger><SystemIdentifier id="SharedCharger"/>
              <ChargingLevel>2</ChargingLevel><ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger>
            <ElectricVehicleCharger><SystemIdentifier id="SharedCharger"/>
              <ChargingLevel>2</ChargingLevel><ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger>
          </ElectricVehicleChargers>
        </Systems>"#,
        )
        .expect_err("duplicate charger IDs must not duplicate the linked vehicle's load");

        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "ElectricVehicleCharger/SystemIdentifier");
                assert_eq!(system_kind, "EV");
                assert_eq!(system_id, "SharedCharger");
                assert_eq!(value_received, "SharedCharger");
            }
            other => panic!("expected InvalidField for duplicate charger IDs, got {other:?}"),
        }
    }

    /// A vehicle ConnectedCharger/@idref that matches no declared
    /// ElectricVehicleCharger must fail closed when ElectricVehicleChargers
    /// is present with other chargers.
    #[test]
    fn ev_rejects_unknown_connected_charger_idref() {
        let unknown_idref_err = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="Vehicle1"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="EVCharger1"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
            <Vehicle><SystemIdentifier id="Vehicle2"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>60</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="MissingCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
          <ElectricVehicleChargers>
            <ElectricVehicleCharger><SystemIdentifier id="EVCharger1"/>
              <ChargingLevel>2</ChargingLevel>
              <ChargingPower>7200</ChargingPower>
            </ElectricVehicleCharger>
          </ElectricVehicleChargers>
        </Systems>"#,
        )
        .expect_err("a ConnectedCharger referencing an undeclared charger must fail closed");

        match unknown_idref_err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "Vehicle/VehicleType/ConnectedCharger");
                assert_eq!(system_kind, "EV");
                assert_eq!(system_id, "Vehicle2");
                assert_eq!(value_received, "MissingCharger");
            }
            other => panic!("expected InvalidField for unknown ConnectedCharger, got {other:?}"),
        }
    }

    /// A Vehicles block containing a ConnectedCharger/@idref must fail closed
    /// even when the ElectricVehicleChargers container is absent altogether.
    #[test]
    fn ev_rejects_connected_charger_when_chargers_container_absent() {
        let absent_chargers_err = resolve_ev_systems(
            r#"<Systems>
          <Vehicles>
            <Vehicle><SystemIdentifier id="OrphanVehicle"/>
              <VehicleType><BatteryElectricVehicle>
                <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>
                <ConnectedCharger idref="AbsentCharger"/>
              </BatteryElectricVehicle></VehicleType>
            </Vehicle>
          </Vehicles>
        </Systems>"#,
        )
        .expect_err(
            "a Vehicles block with ConnectedCharger when ElectricVehicleChargers is absent must fail closed",
        );

        match absent_chargers_err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "Vehicle/VehicleType/ConnectedCharger");
                assert_eq!(system_kind, "EV");
                assert_eq!(system_id, "OrphanVehicle");
                assert_eq!(value_received, "AbsentCharger");
            }
            other => panic!(
                "expected InvalidField when ElectricVehicleChargers is absent, got {other:?}"
            ),
        }
    }

    /// A ConnectedCharger element present without an idref (or with an empty
    /// one) names no charger and must fail closed rather than silently
    /// dropping the vehicle.
    #[test]
    fn ev_rejects_connected_charger_with_missing_or_empty_idref() {
        for connected in [
            "<ConnectedCharger/>",
            "<ConnectedCharger idref=\"\"/>",
            "<ConnectedCharger idref=\"   \"/>",
        ] {
            let err = resolve_ev_systems(&format!(
                r#"<Systems>
                  <Vehicles>
                    <Vehicle><SystemIdentifier id="Vehicle1"/>
                      <VehicleType><BatteryElectricVehicle>
                        <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>
                        {connected}
                      </BatteryElectricVehicle></VehicleType>
                    </Vehicle>
                  </Vehicles>
                  <ElectricVehicleChargers>
                    <ElectricVehicleCharger><SystemIdentifier id="EVCharger1"/>
                      <ChargingLevel>2</ChargingLevel>
                      <ChargingPower>7200</ChargingPower>
                    </ElectricVehicleCharger>
                  </ElectricVehicleChargers>
                </Systems>"#
            ))
            .expect_err("a ConnectedCharger with no usable idref must fail closed");

            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "Vehicle/VehicleType/ConnectedCharger");
                    assert_eq!(system_kind, "EV");
                    assert_eq!(system_id, "Vehicle1");
                    assert!(
                        value_received.trim().is_empty(),
                        "a missing/empty idref reports an empty value, got {value_received:?}"
                    );
                }
                other => panic!("expected InvalidField for a missing idref, got {other:?}"),
            }
        }
    }

    /// A nominal battery capacity is energy, not an annual energy rate.
    /// Rate-dimensioned declarations must fail at the resolver boundary
    /// rather than producing a plausible pack size.
    #[test]
    fn nominal_capacity_rejects_rate_units_for_ev_and_battery() {
        for units in [
            "kWh/year",
            "kWh/yr",
            "Wh/year",
            "Wh/yr",
            "therm/year",
            "therm/yr",
        ] {
            let err = resolve_ev_systems(&format!(
                r#"<Systems>
                  <Vehicles>
                    <Vehicle><SystemIdentifier id="Vehicle1"/>
                      <VehicleType><BatteryElectricVehicle>
                        <Battery><NominalCapacity><Units>{units}</Units><Value>60</Value></NominalCapacity></Battery>
                        <ConnectedCharger idref="EVCharger1"/>
                      </BatteryElectricVehicle></VehicleType>
                    </Vehicle>
                  </Vehicles>
                  <ElectricVehicleChargers>
                    <ElectricVehicleCharger><SystemIdentifier id="EVCharger1"/>
                      <ChargingLevel>2</ChargingLevel><ChargingPower>7200</ChargingPower>
                    </ElectricVehicleCharger>
                  </ElectricVehicleChargers>
                </Systems>"#
            ))
            .expect_err("an energy-per-year unit is not a battery capacity");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path: "Vehicle/VehicleType/BatteryElectricVehicle/Battery/NominalCapacity",
                        ..
                    }
                ),
                "{units} must be rejected as an invalid capacity, got {err:?}"
            );
        }

        let battery_xml = r#"<HPXML><Building><BuildingDetails><Systems>
          <Batteries><Battery><SystemIdentifier id="Bat1"/>
            <RatedPowerOutput>5000</RatedPowerOutput>
            <NominalCapacity><Units>kWh/year</Units><Value>60</Value></NominalCapacity>
          </Battery></Batteries>
        </Systems></BuildingDetails></Building></HPXML>"#;
        let root = parse_xml_document(battery_xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let err = resolve_batteries(details, &DefaultsStore::empty(), &mut specs)
            .expect_err("a stationary battery capacity is not an annual energy rate");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "Battery/NominalCapacity",
                    ..
                }
            ),
            "kWh/year must be rejected as an invalid stationary capacity, got {err:?}"
        );
    }

    /// Published HPXML declares NominalCapacity with maxOccurs="unbounded"
    /// and units in {kWh, Ah}. Both EV and stationary-battery resolvers must
    /// select the kWh declaration regardless of order and reject Ah-only
    /// declarations with a clear kWh diagnostic.
    #[test]
    fn nominal_capacity_selects_kwh_when_paired_with_ah_for_ev_and_battery() {
        let ah_first = "<NominalCapacity><Units>Ah</Units><Value>200</Value></NominalCapacity>\
                        <NominalCapacity><Units>kWh</Units><Value>60</Value></NominalCapacity>";
        let kwh_first = "<NominalCapacity><Units>kWh</Units><Value>60</Value></NominalCapacity>\
                         <NominalCapacity><Units>Ah</Units><Value>200</Value></NominalCapacity>";

        for capacities in [ah_first, kwh_first] {
            let ev_specs = resolve_ev_systems(&format!(
                r#"<Systems>
                  <Vehicles>
                    <Vehicle><SystemIdentifier id="Vehicle1"/>
                      <VehicleType><BatteryElectricVehicle>
                        <Battery>{capacities}</Battery>
                        <ConnectedCharger idref="EVCharger1"/>
                      </BatteryElectricVehicle></VehicleType>
                    </Vehicle>
                  </Vehicles>
                  <ElectricVehicleChargers>
                    <ElectricVehicleCharger><SystemIdentifier id="EVCharger1"/>
                      <ChargingLevel>2</ChargingLevel>
                      <ChargingPower>7200</ChargingPower>
                    </ElectricVehicleCharger>
                  </ElectricVehicleChargers>
                </Systems>"#
            ))
            .expect("EV with paired Ah and kWh NominalCapacity must resolve");
            let ev_cfg = ev_typed_config(&ev_specs);
            assert!(
                (ev_cfg.capacity_j - 60.0 * 3.6e6).abs() < 1e-3,
                "EV must read the 60 kWh declaration, got {} J",
                ev_cfg.capacity_j
            );

            let bat_xml = format!(
                r#"<HPXML><Building><BuildingDetails><Systems>
                  <Batteries><Battery>
                    <SystemIdentifier id="Bat1"/>
                    <RatedPowerOutput>5000</RatedPowerOutput>
                    {capacities}
                  </Battery></Batteries>
                </Systems></BuildingDetails></Building></HPXML>"#
            );
            let root = parse_xml_document(&bat_xml).expect("XML must parse");
            let details = root
                .path(&[&BUILDING, &BUILDING_DETAILS])
                .expect("details must exist");
            let mut bat_specs = Vec::new();
            resolve_batteries(details, &DefaultsStore::empty(), &mut bat_specs)
                .expect("Battery with paired Ah and kWh NominalCapacity must resolve");
            let bat_cfg: BatteryConfig = bat_specs[0]
                .typed_config
                .as_ref()
                .expect("typed_config must be present")
                .typed()
                .expect("must deserialize to BatteryConfig");
            assert!(
                (bat_cfg.capacity_j - 60.0 * 3.6e6).abs() < 1e-3,
                "Battery must read the 60 kWh declaration, got {} J",
                bat_cfg.capacity_j
            );
        }

        // Ah-only declarations remain fail-closed with a diagnostic stating kWh is required.
        let ah_only = "<NominalCapacity><Units>Ah</Units><Value>200</Value></NominalCapacity>";
        let ev_err = resolve_ev_systems(&format!(
            r#"<Systems>
              <Vehicles>
                <Vehicle><SystemIdentifier id="Vehicle1"/>
                  <VehicleType><BatteryElectricVehicle>
                    <Battery>{ah_only}</Battery>
                    <ConnectedCharger idref="EVCharger1"/>
                  </BatteryElectricVehicle></VehicleType>
                </Vehicle>
              </Vehicles>
              <ElectricVehicleChargers>
                <ElectricVehicleCharger><SystemIdentifier id="EVCharger1"/>
                  <ChargingLevel>2</ChargingLevel>
                  <ChargingPower>7200</ChargingPower>
                </ElectricVehicleCharger>
              </ElectricVehicleChargers>
            </Systems>"#
        ))
        .expect_err("EV with Ah-only NominalCapacity must fail closed");
        match ev_err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                reason,
                ..
            } => {
                assert_eq!(
                    path,
                    "Vehicle/VehicleType/BatteryElectricVehicle/Battery/NominalCapacity"
                );
                assert_eq!(system_kind, "EV");
                assert!(
                    reason.contains("kWh"),
                    "Ah-only EV error must state kWh is required, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for Ah-only EV, got {other:?}"),
        }

        let bat_xml = format!(
            r#"<HPXML><Building><BuildingDetails><Systems>
              <Batteries><Battery>
                <SystemIdentifier id="Bat1"/>
                <RatedPowerOutput>5000</RatedPowerOutput>
                {ah_only}
              </Battery></Batteries>
            </Systems></BuildingDetails></Building></HPXML>"#
        );
        let root = parse_xml_document(&bat_xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut bat_specs = Vec::new();
        let bat_err = resolve_batteries(details, &DefaultsStore::empty(), &mut bat_specs)
            .expect_err("Battery with Ah-only NominalCapacity must fail closed");
        match bat_err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                reason,
                ..
            } => {
                assert_eq!(path, "Battery/NominalCapacity");
                assert_eq!(system_kind, "Battery");
                assert!(
                    reason.contains("kWh"),
                    "Ah-only Battery error must state kWh is required, got: {reason}"
                );
            }
            other => panic!("expected InvalidField for Ah-only Battery, got {other:?}"),
        }
    }

    fn resolve_published_hpxml_with_warnings(
        extra_bev_elements: &str,
        extra_vehicle_elements: &str,
        extra_charger_elements: &str,
    ) -> std::result::Result<(Vec<EquipmentSpec>, Vec<Warning>), HpxmlError> {
        let xml = format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site>
                      <SiteType>suburban</SiteType>
                      <Latitude>40.0</Latitude>
                      <Longitude>-105.0</Longitude>
                    </Site>
                    <BuildingConstruction>
                      <ConditionedFloorArea>1500</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">12000</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure><Walls/></Enclosure>
                  <Systems>
                    <Vehicles>
                      <Vehicle>
                        <SystemIdentifier id="Vehicle1"/>
                        <VehicleType>
                          <BatteryElectricVehicle>
                            <Battery>
                              <NominalCapacity>
                                <Units>kWh</Units>
                                <Value>79.29</Value>
                              </NominalCapacity>
                            </Battery>
                            {extra_bev_elements}
                            <ConnectedCharger idref="EVCharger1"/>
                          </BatteryElectricVehicle>
                        </VehicleType>
                        {extra_vehicle_elements}
                      </Vehicle>
                    </Vehicles>
                    <ElectricVehicleChargers>
                      <ElectricVehicleCharger>
                        <SystemIdentifier id="EVCharger1"/>
                        <ChargingLevel>2</ChargingLevel>
                        <ChargingPower>5690.0</ChargingPower>
                        {extra_charger_elements}
                      </ElectricVehicleCharger>
                    </ElectricVehicleChargers>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>"#
        );
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("HPXML must parse");
        let mut warnings = Vec::new();
        let specs = crate::hpxml::equipment::resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut warnings,
        )?;
        Ok((specs, warnings))
    }

    #[test]
    fn published_hpxml_ev_maps_fuel_economy_and_warns_on_unmodeled_fields() {
        let (specs, warnings) = resolve_published_hpxml_with_warnings(
            "<FractionChargedLocation><Location>Home</Location><Percentage>0.7</Percentage></FractionChargedLocation>",
            r#"<MilesDrivenPerYear>1000.0</MilesDrivenPerYear>
               <HoursDrivenPerWeek>0.871731</HoursDrivenPerWeek>
               <FuelEconomyCity><Units>kWh/mile</Units><Value>0.20</Value></FuelEconomyCity>
               <FuelEconomyHighway><Units>kWh/mile</Units><Value>0.24</Value></FuelEconomyHighway>
               <FuelEconomyCombined>
                 <Units>kWh/mile</Units>
                 <Value>0.22002</Value>
               </FuelEconomyCombined>"#,
            "<Count>2</Count><StandbyPower>5.0</StandbyPower>",
        )
        .expect("published HPXML vehicle with usage and economy fields must resolve");

        let cfg = ev_typed_config(&specs);
        let expected_j_per_m = uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(0.22002)
            .get::<uom::si::energy::joule>()
            / uom::si::f64::Length::new::<uom::si::length::mile>(1.0)
                .get::<uom::si::length::meter>();
        let actual = cfg
            .fuel_economy_j_per_m
            .expect("FuelEconomyCombined must populate EvConfig::fuel_economy_j_per_m");
        assert!(
            (actual - expected_j_per_m).abs() < 1e-6,
            "expected {expected_j_per_m} J/m, got {actual} J/m"
        );

        let hpxml_warnings: Vec<&str> = warnings
            .iter()
            .filter(|w| w.source.as_ref() == "hpxml")
            .map(|w| w.message.as_str())
            .collect();
        for field in [
            "MilesDrivenPerYear",
            "HoursDrivenPerWeek",
            "FractionChargedLocation",
            "FuelEconomyCity",
            "FuelEconomyHighway",
            "Count",
            "StandbyPower",
        ] {
            assert!(
                hpxml_warnings.iter().any(|msg| msg.contains(field)),
                "expected structured hpxml warning naming {field}, got: {hpxml_warnings:?}"
            );
        }
        assert_eq!(
            hpxml_warnings.len(),
            1,
            "one modeled charger consolidates its unmodeled fields into one warning: {hpxml_warnings:?}"
        );
    }

    /// Neutral charger metadata needs no degradation warning, while a
    /// charger declared not present produces neither an EV nor warnings
    /// about fields on the vehicle that would have linked to it.
    #[test]
    fn published_hpxml_ev_warnings_respect_neutral_and_absent_chargers() {
        let (specs, warnings) = resolve_published_hpxml_with_warnings(
            "",
            "",
            "<Count>1</Count><StandbyPower>0</StandbyPower>",
        )
        .expect("neutral charger metadata resolves");
        assert!(specs.iter().any(|spec| spec.name == "EV"));
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.message.contains("does not model")),
            "Count=1 and zero StandbyPower need no unmodeled-field warning: {warnings:?}"
        );

        let (specs, warnings) = resolve_published_hpxml_with_warnings(
            "<FractionChargedLocation><Location>Home</Location><Percentage>0.7</Percentage></FractionChargedLocation>",
            "<MilesDrivenPerYear>1000</MilesDrivenPerYear><FuelEconomyCity><Units>kWh/mile</Units><Value>0.2</Value></FuelEconomyCity>",
            "<Type>not present</Type><Count>2</Count><StandbyPower>5</StandbyPower>",
        )
        .expect("a charger declared not present resolves as absent");
        assert!(specs.iter().all(|spec| spec.name != "EV"));
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.message.contains("does not model")),
            "an absent charger must not warn about unmodeled simulation fields: {warnings:?}"
        );
    }

    /// The `mile/kWh` reciprocal and the `mpge` gasoline-equivalent unit map
    /// to the same J/m the catalog uses, case-insensitively.
    #[test]
    fn published_hpxml_ev_maps_reciprocal_and_mpge_fuel_economy_units() {
        for (units, value, kwh_per_mile) in
            [("mile/kWh", "4.0", 0.25), ("MPGe", "135.0", 33.705 / 135.0)]
        {
            let (specs, _) = resolve_published_hpxml_with_warnings(
                "",
                &format!(
                    "<FuelEconomyCombined><Units>{units}</Units><Value>{value}</Value></FuelEconomyCombined>"
                ),
                "",
            )
            .unwrap_or_else(|e| panic!("{value} {units} must resolve, got {e}"));
            let cfg = ev_typed_config(&specs);
            let expected_j_per_m =
                uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(kwh_per_mile)
                    .get::<uom::si::energy::joule>()
                    / uom::si::f64::Length::new::<uom::si::length::mile>(1.0)
                        .get::<uom::si::length::meter>();
            let actual = cfg
                .fuel_economy_j_per_m
                .expect("a supported unit must populate fuel_economy_j_per_m");
            assert!(
                (actual - expected_j_per_m).abs() < 1e-6,
                "{value} {units} must map to {expected_j_per_m} J/m, got {actual} J/m"
            );
        }
    }

    #[test]
    fn published_hpxml_ev_rejects_invalid_fuel_economy() {
        for (units, value) in [
            ("kWh/mile", "0.0"),
            ("kWh/mile", "-0.25"),
            ("kWh/mile", "not-a-number"),
            ("mile/kWh", "0.0"),
            ("mile/kWh", "NaN"),
            ("mpge", "0.0"),
            ("mpge", "inf"),
            ("kWh/mile", "-inf"),
            ("mpg", "100.0"),
            ("km/L", "20.0"),
        ] {
            let err = resolve_published_hpxml_with_warnings(
                "",
                &format!(
                    "<FuelEconomyCombined><Units>{units}</Units><Value>{value}</Value></FuelEconomyCombined>"
                ),
                "",
            )
            .expect_err(&format!(
                "invalid FuelEconomyCombined ({value} {units}) must fail closed"
            ));
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        system_kind: "EV",
                        ..
                    }
                ),
                "expected InvalidField for EV FuelEconomyCombined ({value} {units}), got {err:?}"
            );
        }

        for combined in [
            "<FuelEconomyCombined><Value>0.25</Value></FuelEconomyCombined>",
            "<FuelEconomyCombined><Units>kWh/mile</Units></FuelEconomyCombined>",
        ] {
            let err = resolve_published_hpxml_with_warnings("", combined, "")
                .expect_err("an incomplete FuelEconomyCombined must fail closed");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path: "Vehicle/FuelEconomyCombined",
                        system_kind: "EV",
                        ..
                    }
                ),
                "expected a located InvalidField for {combined}, got {err:?}"
            );
        }
    }

    /// Resolve one published `PVSystem` with optional extra PV-system children
    /// and an optional linked `Inverter` block.
    fn resolve_pv_system_with(
        location: Option<&str>,
        extra_pv_elements: &str,
        inverter_elements: Option<&str>,
    ) -> (
        std::result::Result<Vec<EquipmentSpec>, HpxmlError>,
        Vec<Warning>,
    ) {
        let location_xml = location
            .map(|location| format!("<Location>{location}</Location>"))
            .unwrap_or_default();
        let attached = inverter_elements
            .map(|_| "<AttachedToInverter idref=\"Inverter1\"/>")
            .unwrap_or_default();
        let inverter_xml = inverter_elements
            .map(|elements| {
                format!("<Inverter><SystemIdentifier id=\"Inverter1\"/>{elements}</Inverter>")
            })
            .unwrap_or_default();
        let xml = format!(
            "<HPXML><Building><BuildingDetails><Systems><Photovoltaics>\
             <PVSystem>\
               <SystemIdentifier id=\"PVSystem1\"/>\
               <MaxPowerOutput>5000</MaxPowerOutput>\
               <ArrayTilt>30</ArrayTilt>\
               <ArrayAzimuth>180</ArrayAzimuth>\
               {location_xml}\
               {extra_pv_elements}\
               {attached}\
             </PVSystem>\
             {inverter_xml}\
             </Photovoltaics></Systems></BuildingDetails></Building></HPXML>"
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let result = resolve_pv(details, &DefaultsStore::empty(), &mut specs, &mut warnings);
        (result.map(|()| specs), warnings)
    }

    /// Resolve one published `PVSystem` with an optional `Location` element.
    fn resolve_pv_systems(
        location: Option<&str>,
    ) -> (
        std::result::Result<Vec<EquipmentSpec>, HpxmlError>,
        Vec<Warning>,
    ) {
        resolve_pv_system_with(location, "", None)
    }

    fn resolved_pv_config(specs: &[EquipmentSpec]) -> PvConfig {
        specs[0]
            .typed_config
            .as_ref()
            .expect("typed_config must be present")
            .typed()
            .expect("must deserialize to PvConfig")
    }

    fn resolved_mount_location(specs: &[EquipmentSpec]) -> PvMountLocation {
        resolved_pv_config(specs).mount_location
    }

    /// An omitted `Location` defaults to `Roof` with zero warnings, matching
    /// OS-HPXML `defaults.rb`.
    #[test]
    fn pv_location_omitted_defaults_to_roof_without_warning() {
        let (specs, warnings) = resolve_pv_systems(None);
        let specs = specs.expect("an omitted Location resolves");
        assert_eq!(resolved_mount_location(&specs), PvMountLocation::Roof);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// The published enumeration parses case-insensitively after trimming.
    #[test]
    fn pv_location_parses_each_mount_case_insensitively() {
        for (raw, expected) in [
            ("roof", PvMountLocation::Roof),
            (" Roof ", PvMountLocation::Roof),
            ("GROUND", PvMountLocation::Ground),
            (" Ground ", PvMountLocation::Ground),
            ("other", PvMountLocation::Other),
            ("Other", PvMountLocation::Other),
        ] {
            let (specs, warnings) = resolve_pv_systems(Some(raw));
            let specs = specs.unwrap_or_else(|e| panic!("Location {raw:?} must resolve, got {e}"));
            assert_eq!(
                resolved_mount_location(&specs),
                expected,
                "Location {raw:?}"
            );
            assert!(warnings.is_empty(), "Location {raw:?}: {warnings:?}");
        }
    }

    /// Empty, whitespace-only, `wall` and any unknown spelling fail closed
    /// with a located `InvalidField` naming the received text.
    #[test]
    fn pv_location_invalid_values_fail_closed() {
        for raw in ["", "   ", "wall", "Wall", "basement"] {
            let (result, _) = resolve_pv_systems(Some(raw));
            match result.expect_err("an invalid Location must fail closed") {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    reason,
                } => {
                    assert_eq!(path, "PVSystem/Location");
                    assert_eq!(system_kind, "PV");
                    assert_eq!(system_id, "PVSystem1");
                    assert_eq!(
                        value_received.trim(),
                        raw.trim(),
                        "received value for {raw:?}"
                    );
                    assert!(
                        reason.contains("roof") && reason.contains("ground"),
                        "the reason names the enumeration: {reason}"
                    );
                }
                other => panic!("expected InvalidField for {raw:?}, got {other:?}"),
            }
        }
    }

    /// The mount location selects the HPXML array type while the derived
    /// NOCT stays authoritative: roof (explicit or omitted) maps to
    /// `RoofMounted` (49 C), and ground or other maps to `OpenRack` (45 C).
    #[test]
    fn pv_location_maps_to_hpxml_array_type_and_noct() {
        for (location, expected_array_type) in [
            (None, "RoofMounted"),
            (Some("roof"), "RoofMounted"),
            (Some("ground"), "OpenRack"),
            (Some("other"), "OpenRack"),
        ] {
            let (specs, warnings) = resolve_pv_systems(location);
            let cfg = resolved_pv_config(&specs.expect("resolves"));
            assert_eq!(
                cfg.array_type.as_deref(),
                Some(expected_array_type),
                "Location {location:?}"
            );
            assert_eq!(cfg.noct_c, None, "Location {location:?}");
            assert!(warnings.is_empty(), "Location {location:?}: {warnings:?}");
        }
    }

    /// HPXML module types enable the physical De Soto IAM with the ordinary
    /// glass index for Standard, ThinFilm and omitted modules and the
    /// antireflective Premium index for Premium modules.
    #[test]
    fn pv_module_type_selects_physical_iam_refractive_index() {
        for (module_type, expected_n) in [
            (None, 1.526),
            (Some("Standard"), 1.526),
            (Some("thin film"), 1.526),
            (Some("ThinFilm"), 1.526),
            (Some("Premium"), 1.3),
            (Some("premium"), 1.3),
            (Some(" PREMIUM "), 1.3),
        ] {
            let module_xml = module_type
                .map(|value| format!("<ModuleType>{value}</ModuleType>"))
                .unwrap_or_default();
            let (specs, warnings) = resolve_pv_system_with(None, &module_xml, None);
            let cfg = resolved_pv_config(&specs.expect("resolves"));
            assert_eq!(
                cfg.iam,
                Some(PvIamConfig::Physical {
                    n: expected_n,
                    k_per_m: 4.0,
                    thickness_m: 0.002,
                }),
                "ModuleType {module_type:?}"
            );
            assert!(
                warnings.is_empty(),
                "ModuleType {module_type:?}: {warnings:?}"
            );
        }
    }

    /// An omitted inverter or efficiency defaults to 0.96 on the PVWatts
    /// part-load model with the 1.10 DC:AC ratio, leaving
    /// `inverter_capacity_w` unset so dwelling overrides derive it.
    #[test]
    fn pv_inverter_defaults_to_pvwatts_with_derived_capacity() {
        for inverter in [None, Some("")] {
            let (specs, warnings) = resolve_pv_system_with(None, "", inverter);
            let cfg = resolved_pv_config(&specs.expect("resolves"));
            assert_eq!(cfg.inverter_efficiency, None);
            assert_eq!(cfg.inverter_capacity_w, None);
            assert_eq!(
                cfg.inverter_model,
                Some(PvInverterModelConfig::PvWatts {
                    nominal_efficiency: 0.96,
                    dc_ac_ratio: 1.10,
                }),
                "inverter {inverter:?}"
            );
            assert!(warnings.is_empty(), "inverter {inverter:?}: {warnings:?}");
        }
    }

    /// Omitting InverterEfficiency does not discard an explicit inverter
    /// rating: the default PVWatts curve uses that rating instead of deriving
    /// a replacement from the array capacity.
    #[test]
    fn pv_default_efficiency_preserves_explicit_inverter_capacity() {
        let (specs, warnings) =
            resolve_pv_system_with(None, "", Some("<MaxPowerOutput>4000</MaxPowerOutput>"));
        let cfg = resolved_pv_config(&specs.expect("resolves"));
        assert_eq!(cfg.inverter_capacity_w, Some(4000.0));
        assert_eq!(cfg.inverter_efficiency, None);
        assert_eq!(
            cfg.inverter_model,
            Some(PvInverterModelConfig::PvWatts {
                nominal_efficiency: 0.96,
                dc_ac_ratio: 1.10,
            })
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A present `AttachedToInverter` whose `idref` is missing, empty, or does
    /// not match any declared `<Inverter>` fails closed with `InvalidField`
    /// instead of silently falling back to the 0.96 default and dropping a
    /// declared `MaxPowerOutput`.
    #[test]
    fn pv_dangling_attached_to_inverter_fails_closed() {
        for (attached_xml, expected_received) in [
            (
                "<AttachedToInverter idref=\"MissingInverter\"/>",
                "MissingInverter",
            ),
            ("<AttachedToInverter idref=\"\"/>", ""),
            ("<AttachedToInverter/>", ""),
        ] {
            let xml = format!(
                "<HPXML><Building><BuildingDetails><Systems><Photovoltaics>\
                 <PVSystem>\
                   <SystemIdentifier id=\"PVSystem1\"/>\
                   <MaxPowerOutput>5000</MaxPowerOutput>\
                   <ArrayTilt>30</ArrayTilt>\
                   <ArrayAzimuth>180</ArrayAzimuth>\
                   {attached_xml}\
                 </PVSystem>\
                 <Inverter>\
                   <SystemIdentifier id=\"Inverter1\"/>\
                   <InverterEfficiency>0.98</InverterEfficiency>\
                   <MaxPowerOutput>4000</MaxPowerOutput>\
                 </Inverter>\
                 </Photovoltaics></Systems></BuildingDetails></Building></HPXML>"
            );
            let root = parse_xml_document(&xml).expect("XML must parse");
            let details = root
                .path(&[&BUILDING, &BUILDING_DETAILS])
                .expect("details must exist");
            let mut specs = Vec::new();
            let mut warnings = Vec::new();
            let err = resolve_pv(details, &DefaultsStore::empty(), &mut specs, &mut warnings)
                .expect_err("a dangling AttachedToInverter must fail closed");
            match err {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "PVSystem/AttachedToInverter");
                    assert_eq!(system_kind, "PV");
                    assert_eq!(system_id, "PVSystem1");
                    assert_eq!(value_received, expected_received);
                }
                other => panic!(
                    "{attached_xml}: expected InvalidField for dangling AttachedToInverter, got {other:?}"
                ),
            }
        }
    }

    /// An explicit HPXML inverter keeps its MaxPowerOutput as
    /// `inverter_capacity_w` while a nominal efficiency at or below the
    /// PVWatts limit configures the part-load model with the 1.10 DC:AC default.
    #[test]
    fn pv_explicit_inverter_capacity_and_efficiency_use_pvwatts() {
        for efficiency in [0.97, 0.995] {
            let inverter = format!(
                "<InverterEfficiency>{efficiency}</InverterEfficiency>\
                 <MaxPowerOutput>4000</MaxPowerOutput>"
            );
            let (specs, warnings) = resolve_pv_system_with(None, "", Some(&inverter));
            let cfg = resolved_pv_config(&specs.expect("resolves"));
            assert_eq!(cfg.inverter_capacity_w, Some(4000.0));
            assert_eq!(cfg.inverter_efficiency, None);
            assert_eq!(
                cfg.inverter_model,
                Some(PvInverterModelConfig::PvWatts {
                    nominal_efficiency: efficiency,
                    dc_ac_ratio: 1.10,
                })
            );
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    /// The corrected NZERTF aggregate PV declaration: one 10,240 W DC roof
    /// array of standard fixed modules attached to one inverter declared
    /// 0.955 efficient, optionally carrying its explicit 10,000 W
    /// `MaxPowerOutput`.
    fn resolve_nzertf_pv(
        inverter_max_power_output: Option<&str>,
    ) -> (
        std::result::Result<Vec<EquipmentSpec>, HpxmlError>,
        Vec<Warning>,
    ) {
        let inverter_rating = inverter_max_power_output
            .map(|value| format!("<MaxPowerOutput>{value}</MaxPowerOutput>"))
            .unwrap_or_default();
        let xml = format!(
            "<HPXML><Building><BuildingDetails><Systems><Photovoltaics>\
             <PVSystem>\
               <SystemIdentifier id=\"PVSystem1\"/>\
               <Location>roof</Location>\
               <ModuleType>standard</ModuleType>\
               <Tracking>fixed</Tracking>\
               <ArrayAzimuth>180.0</ArrayAzimuth>\
               <ArrayTilt>18.4</ArrayTilt>\
               <MaxPowerOutput>10240.0</MaxPowerOutput>\
               <AttachedToInverter idref=\"Inverter1\"/>\
             </PVSystem>\
             <Inverter>\
               <SystemIdentifier id=\"Inverter1\"/>\
               {inverter_rating}\
               <InverterEfficiency>0.955</InverterEfficiency>\
             </Inverter>\
             </Photovoltaics></Systems></BuildingDetails></Building></HPXML>"
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let result = resolve_pv(details, &DefaultsStore::empty(), &mut specs, &mut warnings);
        (result.map(|()| specs), warnings)
    }

    /// The corrected NZERTF PV declaration resolves its explicit inverter
    /// rating and efficiency through the PVWatts part-load model: the
    /// 10,240 W DC array keeps its nameplate, the inverter's 10,000 W
    /// `MaxPowerOutput` is the effective AC capacity rather than the derived
    /// 10240/1.10 value, the 0.955 efficiency rides the PVWatts curve below
    /// its part-load limit, and the roof-mounted standard module thermal
    /// defaults apply, all with zero warnings. Dropping the inverter's
    /// `MaxPowerOutput` derives the rating from the array instead, so the
    /// explicit AC-capacity assertion is deletion-sensitive.
    #[test]
    fn nzertf_aggregate_pv_resolves_explicit_inverter_rating_and_efficiency() {
        let (specs, warnings) = resolve_nzertf_pv(Some("10000"));
        let cfg = resolved_pv_config(&specs.expect("the NZERTF PV declaration resolves"));
        assert_eq!(cfg.capacity_w, 10240.0);
        assert_eq!(cfg.inverter_capacity_w, Some(10000.0));
        assert_eq!(cfg.inverter_efficiency, None);
        assert_eq!(
            cfg.inverter_model,
            Some(PvInverterModelConfig::PvWatts {
                nominal_efficiency: 0.955,
                dc_ac_ratio: 1.10,
            })
        );
        assert_eq!(cfg.effective_inverter_capacity_w(), 10000.0);
        assert_eq!(cfg.array_type.as_deref(), Some("RoofMounted"));
        assert_eq!(cfg.module_type.as_deref(), Some("standard"));
        assert!(warnings.is_empty(), "{warnings:?}");

        let (specs, warnings) = resolve_nzertf_pv(None);
        let cfg = resolved_pv_config(&specs.expect("the rating-less NZERTF PV resolves"));
        assert_eq!(cfg.capacity_w, 10240.0);
        assert_eq!(cfg.inverter_capacity_w, None);
        assert!(
            (cfg.effective_inverter_capacity_w() - 10240.0 / 1.10).abs() < 1e-9,
            "an omitted inverter rating must derive from the array through the \
             PVWatts DC:AC ratio, got {}",
            cfg.effective_inverter_capacity_w()
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A synthetic HPXML inverter efficiency in `(0.995, 1.0]` cannot feed the
    /// First-Law-bounded PVWatts curve, so the resolver falls back to the flat
    /// scalar efficiency with a structured warning.
    #[test]
    fn pv_idealized_inverter_efficiency_falls_back_to_scalar_with_warning() {
        for efficiency in [0.996, 1.0] {
            let inverter = format!("<InverterEfficiency>{efficiency}</InverterEfficiency>");
            let (specs, warnings) = resolve_pv_system_with(None, "", Some(&inverter));
            let cfg = resolved_pv_config(&specs.expect("resolves"));
            assert_eq!(cfg.inverter_efficiency, Some(efficiency));
            assert_eq!(cfg.inverter_model, None);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let warning = &warnings[0];
            assert_eq!(warning.source.as_ref(), "hpxml");
            assert!(
                warning.message.contains("PVSystem1")
                    && warning.message.contains("InverterEfficiency")
                    && warning.message.contains("0.995")
                    && warning.message.contains("First Law"),
                "warning must explain the bounded PVWatts curve and fallback: {}",
                warning.message
            );
        }
    }

    /// An explicit inverter efficiency is validated even when the inverter
    /// carries no SystemIdentifier, so a malformed boundary value is never
    /// silently ignored.
    #[test]
    fn pv_invalid_inverter_efficiency_without_an_id_fails_closed() {
        let xml = r#"<HPXML><Building><BuildingDetails><Systems><Photovoltaics>
            <Inverter><InverterEfficiency>1.2</InverterEfficiency></Inverter>
        </Photovoltaics></Systems></BuildingDetails></Building></HPXML>"#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let err = resolve_pv(details, &DefaultsStore::empty(), &mut specs, &mut warnings)
            .expect_err("an invalid inverter efficiency must fail closed without an id");
        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "Inverter/InverterEfficiency");
                assert_eq!(system_kind, "PV");
                assert_eq!(system_id, "unknown");
                assert_eq!(value_received, "1.2");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// An explicit inverter efficiency outside `(0, 1]`, non-finite, or
    /// unparseable fails closed with a located `InvalidField`.
    #[test]
    fn pv_invalid_inverter_efficiency_fails_closed() {
        for raw in ["0", "-0.1", "1.01", "1.5", "NaN", "inf", "-inf", "abc", ""] {
            let inverter = format!("<InverterEfficiency>{raw}</InverterEfficiency>");
            let (result, warnings) = resolve_pv_system_with(None, "", Some(&inverter));
            match result.expect_err("an invalid inverter efficiency must fail closed") {
                HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "Inverter/InverterEfficiency");
                    assert_eq!(system_kind, "PV");
                    assert_eq!(system_id, "Inverter1");
                    assert_eq!(value_received, raw.trim());
                }
                other => panic!("expected InvalidField for {raw:?}, got {other:?}"),
            }
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }
}
