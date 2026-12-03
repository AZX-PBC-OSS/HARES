//! Distributed energy resource (PV, battery, EV, generator) resolution from HPXML.

use std::collections::HashMap;

use hares_equipment::{BatteryConfig, EvConfig, GeneratorConfig, PvConfig};
use hares_types::{FuelType, Warning};

use super::HpxmlError;
use super::building::XmlNode;
use super::equipment::{EquipmentSpec, build_typed_spec};
use super::xml_helpers::{child_energy_j, child_f64, child_text, element_id, parse_fuel};

use super::elements::*;
use crate::defaults::DefaultsStore;

/// kBtu → kWh: 1 kBtu(IT) = 0.293_071_07 kWh exactly.
const KBTU_TO_KWH: f64 = 0.293_071_07;

/// SAE J1772 AC Level 2 maximum charging power (kW): 80 A at 240 V.
const EV_AC_LEVEL_2_MAX_W: f64 = 19200.0;

/// The array azimuth: `ArrayAzimuth`, or else the azimuth OS-HPXML derives
/// from `ArrayOrientation` (`defaults.rb` `apply_pv_systems` through
/// `get_azimuth_from_orientation`), recorded as a warning naming the array.
/// OS-HPXML requires one of the two (EPvalidator.sch).
fn pv_array_azimuth_deg(
    pv: &XmlNode,
    pv_id: &str,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<f64, HpxmlError> {
    if let Some(azimuth_deg) = child_f64(pv, &ARRAY_AZIMUTH) {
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

pub(super) fn resolve_pv(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let Some(photovoltaics) = details.path(&[&SYSTEMS, &PHOTOVOLTAICS]) else {
        return Ok(());
    };

    let mut inverter_eff_by_id: HashMap<String, f64> = HashMap::new();
    let mut inverter_cap_w_by_id: HashMap<String, f64> = HashMap::new();
    for inverter in photovoltaics.children_named(&INVERTER) {
        let Some(id) = element_id(inverter) else {
            continue;
        };
        if let Some(eff) = child_f64(inverter, &INVERTER_EFFICIENCY) {
            inverter_eff_by_id.insert(id.clone(), eff);
        }
        // The inverter's MaxPowerOutput enters in W, stored in W: no
        // conversion on either side.
        if let Some(max_power_w) = child_f64(inverter, &MAX_POWER_OUTPUT) {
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

        let inverter_id = pv
            .child(&ATTACHED_TO_INVERTER)
            .and_then(|n| n.attrs.get("idref"));
        let inverter_eff = inverter_id
            .and_then(|id| inverter_eff_by_id.get(id))
            .copied();
        let inverter_capacity_w = inverter_id
            .and_then(|id| inverter_cap_w_by_id.get(id))
            .copied();

        // The array's MaxPowerOutput enters in W and is stored in W: no
        // conversion on either side.
        let capacity_w = child_f64(pv, &MAX_POWER_OUTPUT)
            .ok_or_else(|| HpxmlError::MissingField {
                path: "PVSystem/MaxPowerOutput",
                system_kind: "PV",
                system_id: pv_id.clone(),
                reason:
                    "DC nameplate power (W) is required to size the array; no silent default permitted",
            })?;

        let tilt_deg = child_f64(pv, &ARRAY_TILT).ok_or_else(|| HpxmlError::MissingField {
            path: "PVSystem/ArrayTilt",
            system_kind: "PV",
            system_id: pv_id.clone(),
            reason: "array tilt (deg) is required by OS-HPXML (EPvalidator.sch) and has no default",
        })?;
        let azimuth_deg = pv_array_azimuth_deg(pv, &pv_id, warnings)?;

        let cfg = PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w,
            tilt_deg: Some(tilt_deg),
            azimuth_deg: Some(azimuth_deg),
            attached_boundary_id: None,
            module_type: child_text(pv, &MODULE_TYPE),
            noct_c: None,
            array_type: None,
            system_losses_fraction: child_f64(pv, &SYSTEM_LOSSES_FRACTION),
            inverter_efficiency: inverter_eff,
            inverter_capacity_w,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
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
        let rated_power_w = child_f64(battery, &RATED_POWER_OUTPUT)
            .ok_or_else(|| HpxmlError::MissingField {
                path: "Battery/RatedPowerOutput",
                system_kind: "Battery",
                system_id: battery_id.clone(),
                reason:
                    "rated charge/discharge power (W) is required to size the inverter; no silent default permitted",
            })?;
        // The nominal capacity enters in kWh (the document's declared
        // unit) and is converted once, with uom, where it is read.
        let capacity_j = child_energy_j(battery, &NOMINAL_CAPACITY).ok_or_else(|| {
            HpxmlError::MissingField {
                path: "Battery/NominalCapacity",
                system_kind: "Battery",
                system_id: battery_id.clone(),
                reason:
                    "nominal energy capacity (kWh) is required to size the pack; no silent default permitted",
            }
        })?;
        let cfg = BatteryConfig {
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
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: child_f64(battery, &ROUND_TRIP_EFFICIENCY).map(f64::sqrt),
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            der_1547: None,
        };
        let mut spec = build_typed_spec("Battery".to_string(), FuelType::Electric, cfg, defaults)?;
        spec.system_id = battery_id_opt;
        specs.push(spec);
    }
    Ok(())
}

pub(super) fn resolve_ev(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
) -> std::result::Result<(), HpxmlError> {
    let Some(evs) = details.path(&[&SYSTEMS, &ELECTRIC_VEHICLES]) else {
        return Ok(());
    };
    for ev in evs.children_named(&ELECTRIC_VEHICLE) {
        let ev_id_opt = element_id(ev);
        let ev_id = ev_id_opt.clone().unwrap_or_else(|| "unknown".to_string());
        // The battery capacity enters in kWh (the document's declared
        // unit) and is converted once, with uom, where it is read.
        let capacity_j = child_energy_j(ev, &BATTERY_CAPACITY).ok_or_else(|| {
            HpxmlError::MissingField {
                path: "ElectricVehicle/BatteryCapacity",
                system_kind: "EV",
                system_id: ev_id.clone(),
                reason:
                    "battery energy capacity (kWh) is required to simulate charging sessions; no silent default permitted",
            }
        })?;
        // MaxChargingPower enters in kW (the document's declared unit)
        // and is converted once, with uom, where it is read.
        let max_charging_power_w = child_f64(ev, &MAX_CHARGING_POWER)
            .map(|kw| uom::si::f64::Power::new::<uom::si::power::kilowatt>(kw).get::<uom::si::power::watt>())
            .ok_or_else(|| HpxmlError::MissingField {
                path: "ElectricVehicle/MaxChargingPower",
                system_kind: "EV",
                system_id: ev_id.clone(),
                reason:
                    "maximum charging power (kW) is required to size the EVSE; no silent default permitted",
            })?;
        // SAE J1772 AC Level 2 tops out at 19.2 kW; anything above is DC
        // power (or a W/kW unit mixup) misread as an AC level, which would
        // size an EVSE the vehicle can never draw.
        if max_charging_power_w > EV_AC_LEVEL_2_MAX_W {
            return Err(HpxmlError::InvalidField {
                path: "ElectricVehicle/MaxChargingPower",
                system_kind: "EV",
                system_id: ev_id,
                value_received: format!("{max_charging_power_w} W"),
                reason: "exceeds the SAE J1772 AC Level 2 maximum of 19200 W; \
                         a charging power above it is DC (or a unit mixup) and \
                         cannot size an AC EVSE",
            });
        }
        let cfg = EvConfig {
            equipment_id: None,
            capacity_j,
            charging_level: child_text(ev, &CHARGING_LEVEL),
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
            power_factor: None,
            charger_capacity_va: None,
            cc_cv_transition_soc: None,
            charging_priority: None,
            discharge_respects_deadline: true,
            der_1547: None,
        };
        let mut spec = build_typed_spec("EV".to_string(), FuelType::Electric, cfg, defaults)?;
        spec.system_id = ev_id_opt;
        specs.push(spec);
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
        let annual_output_kwh = child_f64(generator, &ANNUAL_OUTPUTK_WH);
        let annual_consumption_kbtu = child_f64(generator, &ANNUAL_CONSUMPTIONK_BTU);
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
        let rated_power_w = child_f64(generator, &ELECTRICAL_POWER_OUTPUT)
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
    fn battery_rated_power_output_watts_converts_to_kw() {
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

    /// A charging power above the SAE J1772 AC Level 2 maximum is an error
    /// naming the value and the kW unit: DC fast charge power read as an AC
    /// level would silently size an EVSE the vehicle can never draw.
    #[test]
    fn ev_max_charging_power_above_level_2_is_rejected() {
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <ElectricVehicles>
                      <ElectricVehicle>
                        <SystemIdentifier id="ev1"/>
                        <BatteryCapacity>
                          <Units>kWh</Units>
                          <Value>80</Value>
                        </BatteryCapacity>
                        <MaxChargingPower>11500</MaxChargingPower>
                      </ElectricVehicle>
                    </ElectricVehicles>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        let err = resolve_ev(details, &DefaultsStore::empty(), &mut specs)
            .expect_err("a charging power above the AC Level 2 maximum is rejected");
        // The document's 11500 kW enters converted once (11500000 W);
        // the error names the W value, the 19200 W limit and the
        // replacement's unit.
        let message = err.to_string();
        assert!(
            message.contains("11500000 W") && message.contains("19200 W"),
            "the error names the value and the limit, got: {message}"
        );
    }

    #[test]
    fn ev_22kw_three_phase_ac_is_accepted() {
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <ElectricVehicles>
                      <ElectricVehicle>
                        <SystemIdentifier id="ev1"/>
                        <BatteryCapacity>
                          <Units>kWh</Units>
                          <Value>80</Value>
                        </BatteryCapacity>
                        <ChargingLevel>Level 2</ChargingLevel>
                        <MaxChargingPower>22.0</MaxChargingPower>
                      </ElectricVehicle>
                    </ElectricVehicles>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut specs = Vec::new();
        // On 1d529964 this returns InvalidField: "22000 W" exceeds the 19200 W ceiling.
        resolve_ev(details, &DefaultsStore::empty(), &mut specs)
            .expect("22 kW at 400 V / 32 A three-phase is a valid IEC 61851 Mode 3 AC rating");

        let cfg: EvConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("typed_config must be present")
            .typed()
            .expect("must deserialize to EvConfig");
        assert!((cfg.max_charging_power_w - 22_000.0).abs() < 1e-9);
    }
}
