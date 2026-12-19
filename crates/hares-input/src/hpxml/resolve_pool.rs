//! HPXML pool, hot tub, and spa equipment load resolution.
//!
//! Parses `<Pools>/<Pool>`, `<HotTubs>/<HotTub>`, and `<Spas>` elements
//! from `<BuildingDetails>` and creates `EquipmentSpec` entries for
//! pool pumps, pool heaters, spa pumps, and spa heaters.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use hares_physics::units as conv;
use hares_types::{FuelType, Warning};

use super::HpxmlError;
use super::building::XmlNode;
use super::equipment::{EquipmentSpec, build_spec};
use super::xml_helpers::{
    child_annual_energy_j, child_annual_energy_with_carrier, child_f64, child_text, element_id,
    parse_schedule_extension_params, resolve_local_ref,
};

use super::elements::*;
use crate::defaults::DefaultsStore;

/// HPXML PoolType enumeration values (also used for HotTub/Type).
const VALID_POOL_TYPES: [&str; 6] = [
    "in ground",
    "on ground",
    "above ground",
    "other",
    "unknown",
    "none",
];

// ---------------------------------------------------------------------------
// Parsed pool equipment load data
// ---------------------------------------------------------------------------

/// Extracted pool equipment loads used for LocalReference resolution.
///
/// Pool elements are keyed by `SystemIdentifier/@id`. An attached permanent
/// spa references a Pool via `AttachedToPool/@idref` and inherits these loads
/// as "Spa Pump" / "Spa Heater" specs. A standalone permanent spa resolves
/// its own direct pump and heater loads through the shared spa helpers.
#[derive(Default)]
pub(super) struct PoolEquipmentLoads {
    pub(super) pump_params: Option<Map<String, Value>>,
    pub(super) heater_params: Option<Map<String, Value>>,
    pub(super) heater_fuel: FuelType,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Resolve pool, hot tub, and spa equipment from `<BuildingDetails>`.
/// Pools are resolved first so their equipment loads can be shared with
/// attached permanent spas through `AttachedToPool` LocalReferences.
pub(super) fn resolve_pool_and_spa_loads(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    let pool_equipment = resolve_pools(details, defaults, specs, warnings)?;
    resolve_hot_tubs(details, defaults, specs, warnings)?;
    resolve_spas(details, defaults, specs, &pool_equipment, warnings)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pools
// ---------------------------------------------------------------------------

fn resolve_pools(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> Result<HashMap<String, PoolEquipmentLoads>, HpxmlError> {
    let mut lookup: HashMap<String, PoolEquipmentLoads> = HashMap::new();
    let Some(pools) = details.child(&POOLS) else {
        return Ok(lookup);
    };
    for pool in pools.children_named(&POOL) {
        let pool_id = element_id(pool).unwrap_or_default();
        let pool_type = validate_pool_type(child_text(pool, &TYPE), "Pool", warnings);
        tracing::info!(
            pool_type = %pool_type,
            pool_id = %if pool_id.is_empty() { "none" } else { pool_id.as_str() },
            "Parsing pool equipment from HPXML <Pools>/<Pool>"
        );
        let mut loads = PoolEquipmentLoads::default();
        resolve_pool_pumps(pool, &pool_type, defaults, specs, &mut loads)?;
        resolve_pool_heater(pool, &pool_type, defaults, specs, &mut loads)?;
        if !pool_id.is_empty() && (loads.pump_params.is_some() || loads.heater_params.is_some()) {
            lookup.insert(pool_id, loads);
        }
    }
    Ok(lookup)
}

fn resolve_pool_pumps(
    pool: &XmlNode,
    pool_type: &str,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    loads: &mut PoolEquipmentLoads,
) -> Result<(), HpxmlError> {
    let Some(pumps) = pool.child(&POOL_PUMPS).or_else(|| pool.child(&PUMPS)) else {
        return Ok(());
    };
    for pump in pumps
        .children_named(&POOL_PUMP)
        .chain(pumps.children_named(&PUMP))
    {
        let extension_params = parse_schedule_extension_params(pump, "", "Pool Pump")?;
        let Some(annual_j) = child_annual_energy_j(pump)? else {
            continue;
        };
        let mut params = Map::new();
        params.insert("annual_electric_j".to_string(), json!(annual_j));
        for (k, v) in extension_params {
            params.insert(k, v);
        }
        loads.pump_params = Some(params.clone());
        specs.push(build_spec(
            "Pool Pump".to_string(),
            FuelType::Electric,
            params,
            defaults,
        ));
        tracing::info!(
            annual_j,
            pool_type = %pool_type,
            "Pool pump load from HPXML <Pools>/<Pool> (annual_electric_J)"
        );
    }
    Ok(())
}

fn resolve_pool_heater(
    pool: &XmlNode,
    pool_type: &str,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    loads: &mut PoolEquipmentLoads,
) -> Result<(), HpxmlError> {
    let Some(heater) = pool.child(&HEATER) else {
        return Ok(());
    };
    // The declared `Load` unit names the carrier; route it to that parser
    // so a gas heater never probes the electric parser and warns
    // spuriously before its fuel parse succeeds.
    let extension_params = parse_schedule_extension_params(heater, "", "Pool Heater")?;
    let Some((carrier, annual_j)) = child_annual_energy_with_carrier(heater)? else {
        return Ok(());
    };
    let fuel = carrier.fuel_type();
    let mut params = Map::new();
    params.insert(carrier.raw_key().to_string(), json!(annual_j));
    for (k, v) in extension_params {
        params.insert(k, v);
    }
    loads.heater_params = Some(params.clone());
    loads.heater_fuel = fuel;
    specs.push(build_spec(
        "Pool Heater".to_string(),
        fuel,
        params,
        defaults,
    ));
    tracing::info!(
        annual_j,
        pool_type = %pool_type,
        fuel = ?fuel,
        "Pool heater load from HPXML <Pools>/<Pool>"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// HotTubs
// ---------------------------------------------------------------------------

fn resolve_hot_tubs(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    let Some(tubs) = details.child(&HOT_TUBS) else {
        return Ok(());
    };
    for tub in tubs.children_named(&HOT_TUB) {
        let tub_type = validate_pool_type(child_text(tub, &TYPE), "HotTub", warnings);
        tracing::info!(
            tub_type = %tub_type,
            "Parsing hot tub equipment from HPXML <HotTubs>/<HotTub>"
        );
        resolve_spa_pumps(
            tub,
            "HotTub",
            &tub_type,
            defaults,
            specs,
            MissingLoadPolicy::Skip,
        )?;
        resolve_spa_heater(
            tub,
            "HotTub",
            &tub_type,
            defaults,
            specs,
            MissingLoadPolicy::Skip,
        )?;
    }
    Ok(())
}

/// How a hot tub or permanent spa container treats a declared pump or heater
/// whose annual load cannot be resolved. Hot tubs intentionally tolerate
/// missing loads; permanent spas fail closed so a declared load never
/// disappears silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingLoadPolicy {
    Skip,
    Reject,
}

/// Resolve a HotTub or PermanentSpa container's pump loads into `Spa Pump`
/// specs. Both containers share the `Pumps/Pump` vocabulary; a HotTub also
/// accepts the prefixed `HotTubPumps/HotTubPump` spelling.
fn resolve_spa_pumps(
    container: &XmlNode,
    container_name: &'static str,
    tub_type: &str,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    missing_load_policy: MissingLoadPolicy,
) -> Result<(), HpxmlError> {
    let Some(pumps) = container
        .child(&HOT_TUB_PUMPS)
        .or_else(|| container.child(&PUMPS))
    else {
        return Ok(());
    };
    for pump in pumps
        .children_named(&HOT_TUB_PUMP)
        .chain(pumps.children_named(&PUMP))
    {
        let extension_params = parse_schedule_extension_params(pump, "", "Spa Pump")?;
        let Some(annual_j) = child_annual_energy_j(pump)? else {
            if missing_load_policy == MissingLoadPolicy::Reject {
                return Err(HpxmlError::InvalidField {
                    path: "PermanentSpa/Pumps/Pump/Load",
                    system_kind: container_name,
                    system_id: element_id(pump)
                        .or_else(|| element_id(container))
                        .unwrap_or_else(|| "unknown".to_string()),
                    value_received: "<absent>".to_string(),
                    reason: "a declared permanent spa pump must resolve its annual electric \
                             load; missing or unsupported Load units are rejected, not skipped"
                        .into(),
                });
            }
            continue;
        };
        let mut params = Map::new();
        params.insert("annual_electric_j".to_string(), json!(annual_j));
        for (k, v) in extension_params {
            params.insert(k, v);
        }
        specs.push(build_spec(
            "Spa Pump".to_string(),
            FuelType::Electric,
            params,
            defaults,
        ));
        tracing::info!(
            annual_j,
            tub_type = %tub_type,
            container = container_name,
            "Spa pump load from HPXML container (annual_electric_J)"
        );
    }
    Ok(())
}

fn resolve_spa_heater(
    container: &XmlNode,
    container_name: &'static str,
    tub_type: &str,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    missing_load_policy: MissingLoadPolicy,
) -> Result<(), HpxmlError> {
    let Some(heater) = container.child(&HEATER) else {
        return Ok(());
    };
    let extension_params = parse_schedule_extension_params(heater, "", "Spa Heater")?;
    let Some((carrier, annual_j)) = child_annual_energy_with_carrier(heater)? else {
        if missing_load_policy == MissingLoadPolicy::Reject {
            return Err(HpxmlError::InvalidField {
                path: "PermanentSpa/Heater/Load",
                system_kind: container_name,
                system_id: element_id(heater)
                    .or_else(|| element_id(container))
                    .unwrap_or_else(|| "unknown".to_string()),
                value_received: "<absent>".to_string(),
                reason: "a declared permanent spa heater must resolve its annual load; \
                         missing or unsupported Load units are rejected, not skipped"
                    .into(),
            });
        }
        return Ok(());
    };
    let fuel = carrier.fuel_type();
    let mut params = Map::new();
    params.insert(carrier.raw_key().to_string(), json!(annual_j));
    for (k, v) in extension_params {
        params.insert(k, v);
    }
    specs.push(build_spec("Spa Heater".to_string(), fuel, params, defaults));
    tracing::info!(
        annual_j,
        tub_type = %tub_type,
        container = container_name,
        fuel = ?fuel,
        "Spa heater load from HPXML container"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Spas
// ---------------------------------------------------------------------------

fn resolve_spas(
    details: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    pool_equipment: &HashMap<String, PoolEquipmentLoads>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    let Some(spas) = details.child(&SPAS) else {
        return Ok(());
    };
    resolve_permanent_spas(spas, defaults, specs, pool_equipment, warnings)?;
    resolve_portable_electric_spas(spas, defaults, specs)?;
    Ok(())
}

fn resolve_permanent_spas(
    spas: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    pool_equipment: &HashMap<String, PoolEquipmentLoads>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    for spa in spas.children_named(&PERMANENT_SPA) {
        let attached = spa.child(&ATTACHED_TO_POOL);
        let has_direct_loads = spa.child(&PUMPS).is_some() || spa.child(&HEATER).is_some();
        if attached.is_some() && has_direct_loads {
            let idref = attached
                .and_then(|a| a.attrs.get("idref"))
                .map(|s| s.as_str())
                .unwrap_or("<absent>")
                .to_string();
            return Err(HpxmlError::InvalidField {
                path: "PermanentSpa/AttachedToPool",
                system_kind: "PermanentSpa",
                system_id: element_id(spa).unwrap_or_else(|| "unknown".to_string()),
                value_received: idref,
                reason: "a PermanentSpa cannot declare both AttachedToPool and direct \
                         Pumps or Heater loads; declare one source of spa loads"
                    .into(),
            });
        }
        if attached.is_none() && has_direct_loads {
            let spa_type = validate_pool_type(child_text(spa, &TYPE), "PermanentSpa", warnings);
            tracing::info!(
                spa_type = %spa_type,
                "Parsing permanent spa equipment from HPXML <Spas>/<PermanentSpa>"
            );
            let prior_spec_count = specs.len();
            let resolved = (|| -> Result<(), HpxmlError> {
                resolve_spa_pumps(
                    spa,
                    "PermanentSpa",
                    &spa_type,
                    defaults,
                    specs,
                    MissingLoadPolicy::Reject,
                )?;
                resolve_spa_heater(
                    spa,
                    "PermanentSpa",
                    &spa_type,
                    defaults,
                    specs,
                    MissingLoadPolicy::Reject,
                )?;
                Ok(())
            })();
            if resolved.is_err() || specs.len() == prior_spec_count {
                specs.truncate(prior_spec_count);
            }
            resolved?;
            if specs.len() > prior_spec_count {
                continue;
            }
            return Err(HpxmlError::InvalidField {
                path: "PermanentSpa/Pumps",
                system_kind: "PermanentSpa",
                system_id: element_id(spa).unwrap_or_else(|| "unknown".to_string()),
                value_received: "<empty>".to_string(),
                reason: "a permanent spa with direct load containers must declare at least one \
                         resolvable pump or heater load"
                    .into(),
            });
        }
        let Some(attached_el) = attached else {
            return Err(HpxmlError::InvalidField {
                path: "PermanentSpa",
                system_kind: "PermanentSpa",
                system_id: element_id(spa).unwrap_or_else(|| "unknown".to_string()),
                value_received: "<absent>".to_string(),
                reason: "a PermanentSpa declares no load source; declare AttachedToPool or \
                         direct Pumps or Heater loads"
                    .into(),
            });
        };
        let Some(loads) = resolve_local_ref(spa, &ATTACHED_TO_POOL, pool_equipment) else {
            let idref = attached_el
                .attrs
                .get("idref")
                .map(|s| s.as_str())
                .unwrap_or("<absent>")
                .to_string();
            return Err(HpxmlError::InvalidField {
                path: "PermanentSpa/AttachedToPool",
                system_kind: "PermanentSpa",
                system_id: element_id(spa).unwrap_or_else(|| "unknown".to_string()),
                value_received: idref,
                reason: "the AttachedToPool idref does not resolve to a resolved pool \
                         equipment load; a spa whose pump and heater loads cannot be \
                         found is rejected, not skipped"
                    .into(),
            });
        };
        tracing::info!("PermanentSpa resolved pool equipment via AttachedToPool/@idref");
        if let Some(ref pump_params) = loads.pump_params {
            specs.push(build_spec(
                "Spa Pump".to_string(),
                FuelType::Electric,
                pump_params.clone(),
                defaults,
            ));
        }
        if let Some(ref heater_params) = loads.heater_params {
            specs.push(build_spec(
                "Spa Heater".to_string(),
                loads.heater_fuel,
                heater_params.clone(),
                defaults,
            ));
        }
    }
    Ok(())
}

fn resolve_portable_electric_spas(
    spas: &XmlNode,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
) -> Result<(), HpxmlError> {
    for spa in spas.children_named(&PORTABLE_ELECTRIC_SPA) {
        let mut params = Map::new();
        if let Some(kwh) = child_f64(spa, &TOTAL_ANNUAL_POWER_CONSUMPTION_IN_STANDBY_MODE)? {
            // The HPXML element's annual consumption is kWh; the raw key is
            // J: one conversion at the write.
            let j = kwh * 3.6e6;
            params.insert("annual_electric_j".to_string(), json!(j));
            tracing::info!(
                load_kwh = kwh,
                "PortableElectricSpa standby load from \
                 TotalAnnualPowerConsumptionInStandbyMode (annual_electric_kWh), \
                 written to annual_electric_j"
            );
        } else if let Some(watts) = child_f64(spa, &STANDBY_POWER)? {
            let j = conv::power_watt_to_j_per_year(watts);
            params.insert("annual_electric_j".to_string(), json!(j));
            tracing::info!(
                standby_power_w = watts,
                load_j = j,
                "PortableElectricSpa standby load from StandbyPower \
                 converted to annual_electric_j (W * 8760 h * 3600 s)"
            );
        }
        if params.contains_key("annual_electric_j") {
            specs.push(build_spec(
                "Spa Pump".to_string(),
                FuelType::Electric,
                params,
                defaults,
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Validate a PoolType / HotTub Type value against the HPXML enumeration.
///
/// Returns the validated type string or `"unknown"` for absent/unrecognized values.
/// An unrecognized value that is present emits a `tracing::warn!` and a
/// structured `"hpxml"` warning naming the element and unrecognized value;
/// an absent `<Type>` stays silent (there is nothing to correct).
fn validate_pool_type(raw: Option<String>, element: &str, warnings: &mut Vec<Warning>) -> String {
    match raw {
        Some(ref t) if VALID_POOL_TYPES.contains(&t.as_str()) => t.clone(),
        Some(other) => {
            tracing::warn!(
                pool_type = %other,
                element,
                valid = ?VALID_POOL_TYPES,
                "Unrecognized <{element}>/Type value; treating as 'unknown'",
            );
            warnings.push(Warning::new(
                "hpxml",
                format!(
                    "<{element}>/Type '{other}' is not a recognized HPXML pool type; \
                     treating it as 'unknown'"
                ),
            ));
            "unknown".to_string()
        }
        None => "unknown".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::test_support::captured_warnings;
    use crate::hpxml::building::parse_building;

    #[test]
    fn pools_parsed_into_pool_pump_and_heater_specs() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>unknown</Type>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>2700.0</Value>
                      </Load>
                      <extension>
                        <UsageMultiplier>0.9</UsageMultiplier>
                        <WeekdayScheduleFractions>0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1</WeekdayScheduleFractions>
                        <MonthlyScheduleMultipliers>1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0</MonthlyScheduleMultipliers>
                      </extension>
                    </PoolPump>
                  </PoolPumps>
                  <Heater>
                    <Load>
                      <Units>therm/year</Units>
                      <Value>500.0</Value>
                    </Load>
                    <extension>
                      <UsageMultiplier>0.9</UsageMultiplier>
                      <WeekdayScheduleFractions>0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2,0.2</WeekdayScheduleFractions>
                      <MonthlyScheduleMultipliers>2.0,2.0,2.0,2.0,2.0,2.0,2.0,2.0,2.0,2.0,2.0,2.0</MonthlyScheduleMultipliers>
                    </extension>
                  </Heater>
                </Pool>
              </Pools>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Pool Pump")
            .expect("Pool Pump spec should exist");
        assert_eq!(pump.fuel_type, FuelType::Electric);
        assert_eq!(
            pump.parameters
                .get("annual_electric_j")
                .and_then(|v| v.as_f64()),
            Some(2700.0 * 3.6e6)
        );
        assert_eq!(
            pump.parameters
                .get("usage_multiplier")
                .and_then(|v| v.as_f64()),
            Some(0.9)
        );
        assert!(pump.parameters.contains_key("weekday_schedule_fractions"));

        let heater = specs
            .iter()
            .find(|s| s.name == "Pool Heater")
            .expect("Pool Heater spec should exist");
        assert_eq!(heater.fuel_type, FuelType::Gas);
        assert_eq!(
            heater
                .parameters
                .get("annual_gas_j")
                .and_then(|v| v.as_f64()),
            Some(500.0 * 105505600.0)
        );
        assert_eq!(
            heater
                .parameters
                .get("usage_multiplier")
                .and_then(|v| v.as_f64()),
            Some(0.9)
        );
        assert!(heater.parameters.contains_key("weekday_schedule_fractions"));
    }

    #[test]
    fn hot_tubs_parsed_into_spa_pump_and_heater_specs() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <HotTubs>
                <HotTub>
                  <Type>unknown</Type>
                  <HotTubPumps>
                    <HotTubPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>1000.0</Value>
                      </Load>
                    </HotTubPump>
                  </HotTubPumps>
                  <Heater>
                    <Load>
                      <Units>kWh/year</Units>
                      <Value>1300.0</Value>
                    </Load>
                  </Heater>
                </HotTub>
              </HotTubs>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Spa Pump")
            .expect("Spa Pump spec should exist (from HotTubs)");
        assert_eq!(pump.fuel_type, FuelType::Electric);
        assert_eq!(
            pump.parameters
                .get("annual_electric_j")
                .and_then(|v| v.as_f64()),
            Some(1000.0 * 3.6e6)
        );

        let heater = specs
            .iter()
            .find(|s| s.name == "Spa Heater")
            .expect("Spa Heater spec should exist (from HotTubs)");
        assert_eq!(heater.fuel_type, FuelType::Electric);
        assert_eq!(
            heater
                .parameters
                .get("annual_electric_j")
                .and_then(|v| v.as_f64()),
            Some(1300.0 * 3.6e6)
        );
    }

    #[test]
    fn no_pools_element_resolves_without_error() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        assert!(
            specs.iter().all(|s| s.name != "Pool Pump"
                && s.name != "Pool Heater"
                && s.name != "Spa Pump"
                && s.name != "Spa Heater"),
            "no pool/spa specs should be created when XML has no <Pools>, <HotTubs>, or <Spas> elements"
        );
    }

    #[test]
    fn portable_electric_spa_parsed_into_spa_pump_spec() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Spas>
                <PortableElectricSpa>
                  <StandbyPower>500</StandbyPower>
                </PortableElectricSpa>
              </Spas>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Spa Pump")
            .expect("Spa Pump spec should exist (from PortableElectricSpa)");
        assert_eq!(pump.fuel_type, FuelType::Electric);
        let annual_j = pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j should be present");
        assert!((annual_j - 4380.0 * 3.6e6).abs() < 0.01);
    }

    #[test]
    fn portable_electric_spa_prefers_total_annual_over_standby_power() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Spas>
                <PortableElectricSpa>
                  <StandbyPower>500</StandbyPower>
                  <TotalAnnualPowerConsumptionInStandbyMode>8760</TotalAnnualPowerConsumptionInStandbyMode>
                </PortableElectricSpa>
              </Spas>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Spa Pump")
            .expect("Spa Pump spec should exist");
        let annual_j = pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j should be present");
        assert!((annual_j - 8760.0 * 3.6e6).abs() < 0.01);
    }

    #[test]
    fn permanent_spa_resolves_pool_equipment_via_idref() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <SystemIdentifier id="Pool1"/>
                  <Type>in ground</Type>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>3000.0</Value>
                      </Load>
                    </PoolPump>
                  </PoolPumps>
                  <Heater>
                    <Load>
                      <Units>therm/year</Units>
                      <Value>400.0</Value>
                    </Load>
                  </Heater>
                </Pool>
              </Pools>
              <Spas>
                <PermanentSpa>
                  <AttachedToPool idref="Pool1"/>
                </PermanentSpa>
              </Spas>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pool_pump = specs
            .iter()
            .find(|s| s.name == "Pool Pump")
            .expect("Pool Pump spec should exist");
        let pool_pump_j = pool_pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64());
        assert_eq!(pool_pump_j, Some(3000.0 * 3.6e6));

        let pool_heater = specs
            .iter()
            .find(|s| s.name == "Pool Heater")
            .expect("Pool Heater spec should exist");
        assert_eq!(pool_heater.fuel_type, FuelType::Gas);
        let pool_heater_j = pool_heater
            .parameters
            .get("annual_gas_j")
            .and_then(|v| v.as_f64());
        assert_eq!(pool_heater_j, Some(400.0 * 105505600.0));

        let spa_pump = specs
            .iter()
            .find(|s| s.name == "Spa Pump")
            .expect("Spa Pump spec should exist (resolved from Pool via idref)");
        assert_eq!(spa_pump.fuel_type, FuelType::Electric);
        let spa_pump_j = spa_pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64());
        assert_eq!(spa_pump_j, Some(3000.0 * 3.6e6));

        let spa_heater = specs
            .iter()
            .find(|s| s.name == "Spa Heater")
            .expect("Spa Heater spec should exist (resolved from Pool via idref)");
        assert_eq!(spa_heater.fuel_type, FuelType::Gas);
        let spa_heater_j = spa_heater
            .parameters
            .get("annual_gas_j")
            .and_then(|v| v.as_f64());
        assert_eq!(spa_heater_j, Some(400.0 * 105505600.0));
    }

    #[test]
    fn permanent_spa_with_direct_pump_and_heater_loads() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Spas>
                <PermanentSpa>
                  <SystemIdentifier id="PermanentSpa1"/>
                  <Type>unknown</Type>
                  <Pumps>
                    <Pump>
                      <SystemIdentifier id="PermanentSpa1Pump"/>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>1021.4481814971753</Value>
                      </Load>
                    </Pump>
                  </Pumps>
                  <Heater>
                    <SystemIdentifier id="PermanentSpa1Heater"/>
                    <Load>
                      <Units>therm/year</Units>
                      <Value>80.10838068181819</Value>
                    </Load>
                  </Heater>
                </PermanentSpa>
              </Spas>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("a permanent spa with its own pump and heater loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Spa Pump")
            .expect("Spa Pump spec should exist");
        assert_eq!(pump.fuel_type, FuelType::Electric);
        assert!(
            (pump
                .parameters
                .get("annual_electric_j")
                .and_then(|v| v.as_f64())
                .expect("annual_electric_j")
                - 1021.4481814971753 * 3.6e6)
                .abs()
                < 1.0
        );
        let heater = specs
            .iter()
            .find(|s| s.name == "Spa Heater")
            .expect("Spa Heater spec should exist");
        assert_eq!(heater.fuel_type, FuelType::Gas);
        assert!(
            (heater
                .parameters
                .get("annual_gas_j")
                .and_then(|v| v.as_f64())
                .expect("annual_gas_j")
                - 80.10838068181819 * 105505600.0)
                .abs()
                < 1.0
        );
    }

    #[test]
    fn permanent_spa_without_resolvable_direct_loads_errors() {
        let building = parse_building(&pool_document(
            "<Spas><PermanentSpa><SystemIdentifier id=\"PermanentSpa1\"/>\
             <Pumps/></PermanentSpa></Spas>",
        ))
        .expect("parse building");
        let mut specs = Vec::new();

        let err = resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an empty direct pump container must not hide the missing spa loads");

        assert!(matches!(err, HpxmlError::InvalidField { .. }));
        let message = err.to_string();
        assert!(message.contains("PermanentSpa/Pumps"), "got: {message}");
        assert!(!message.contains("AttachedToPool"), "got: {message}");
        assert!(specs.is_empty());
    }

    #[test]
    fn permanent_spa_rejects_simultaneous_attached_to_pool_and_direct_loads() {
        let body = r#"
            <Pools>
              <Pool>
                <SystemIdentifier id="Pool1"/>
                <Type>unknown</Type>
                <Pumps>
                  <Pump>
                    <SystemIdentifier id="Pool1Pump"/>
                    <Load><Units>kWh/year</Units><Value>2500.0</Value></Load>
                  </Pump>
                </Pumps>
              </Pool>
            </Pools>
            <Spas>
              <PermanentSpa>
                <SystemIdentifier id="PermanentSpa1"/>
                <AttachedToPool idref="Pool1"/>
                <Pumps>
                  <Pump>
                    <SystemIdentifier id="PermanentSpa1Pump"/>
                    <Load><Units>kWh/year</Units><Value>900.0</Value></Load>
                  </Pump>
                </Pumps>
              </PermanentSpa>
            </Spas>
        "#;
        let building = parse_building(&pool_document(body)).expect("parse building");
        let mut specs = Vec::new();
        let err = resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err(
            "a PermanentSpa declaring both AttachedToPool and direct loads must fail closed",
        );
        let message = err.to_string();
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    system_kind: "PermanentSpa",
                    ..
                }
            ) && message.contains("PermanentSpa1")
                && message.contains("AttachedToPool"),
            "error must reject the ambiguous combination naming PermanentSpa1 and AttachedToPool, got: {message}"
        );
    }

    #[test]
    fn permanent_spa_rejects_unusable_declared_load_alongside_usable_sibling() {
        // Case 1: valid heater alongside an unusable pump (missing Load).
        let heater_and_bad_pump = r#"
            <Spas>
              <PermanentSpa>
                <SystemIdentifier id="PermanentSpa1"/>
                <Pumps>
                  <Pump>
                    <SystemIdentifier id="PermanentSpa1BadPump"/>
                  </Pump>
                </Pumps>
                <Heater>
                  <SystemIdentifier id="PermanentSpa1Heater"/>
                  <Load><Units>therm/year</Units><Value>80.0</Value></Load>
                </Heater>
              </PermanentSpa>
            </Spas>
        "#;
        // Case 2: two pumps where the first resolves and the second is missing Value.
        let good_and_bad_pump = r#"
            <Spas>
              <PermanentSpa>
                <SystemIdentifier id="PermanentSpa2"/>
                <Pumps>
                  <Pump>
                    <SystemIdentifier id="PermanentSpa2GoodPump"/>
                    <Load><Units>kWh/year</Units><Value>1000.0</Value></Load>
                  </Pump>
                  <Pump>
                    <SystemIdentifier id="PermanentSpa2BadPump"/>
                    <Load><Units>kWh/year</Units></Load>
                  </Pump>
                </Pumps>
              </PermanentSpa>
            </Spas>
        "#;
        // Case 3: a valid pump alongside a heater whose Load is missing Value.
        let good_pump_and_bad_heater = r#"
            <Spas>
              <PermanentSpa>
                <SystemIdentifier id="PermanentSpa3"/>
                <Pumps>
                  <Pump>
                    <SystemIdentifier id="PermanentSpa3GoodPump"/>
                    <Load><Units>kWh/year</Units><Value>1000.0</Value></Load>
                  </Pump>
                </Pumps>
                <Heater>
                  <SystemIdentifier id="PermanentSpa3BadHeater"/>
                  <Load><Units>therm/year</Units></Load>
                </Heater>
              </PermanentSpa>
            </Spas>
        "#;

        for (label, body, expected_id) in [
            (
                "valid heater + missing pump load",
                heater_and_bad_pump,
                "PermanentSpa1BadPump",
            ),
            (
                "valid pump + missing sibling load value",
                good_and_bad_pump,
                "PermanentSpa2BadPump",
            ),
            (
                "valid pump + missing heater load value",
                good_pump_and_bad_heater,
                "PermanentSpa3BadHeater",
            ),
        ] {
            let building = parse_building(&pool_document(body)).expect("parse building");
            let mut specs = Vec::new();
            let err = resolve_pool_and_spa_loads(
                &building.details_xml,
                &DefaultsStore::empty(),
                &mut specs,
                &mut Vec::new(),
            )
            .expect_err(&format!(
                "{label}: a usable sibling must not hide an unusable declared spa load"
            ));
            let message = err.to_string();
            assert!(
                matches!(err, HpxmlError::InvalidField { .. })
                    && !message.contains("AttachedToPool")
                    && message.contains(expected_id),
                "{label}: error must report the unresolved direct load naming {expected_id} without blaming AttachedToPool, got: {message}"
            );
            assert!(
                specs.is_empty(),
                "{label}: a rejected spa must not retain a partially resolved sibling"
            );
        }
    }

    #[test]
    fn standalone_permanent_spa_direct_load_failure_reports_direct_load_path_not_attached_to_pool()
    {
        let building = parse_building(&pool_document(
            "<Spas><PermanentSpa><SystemIdentifier id=\"PermanentSpa1\"/>\
             <Pumps><Pump><SystemIdentifier id=\"PermanentSpa1Pump\"/></Pump></Pumps>\
             </PermanentSpa></Spas>",
        ))
        .expect("parse building");
        let mut specs = Vec::new();

        let err = resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("a standalone spa with an unusable direct pump load must fail closed");

        let message = err.to_string();
        assert!(
            matches!(err, HpxmlError::InvalidField { .. }),
            "expected InvalidField, got: {err:?}"
        );
        assert!(
            !message.contains("AttachedToPool"),
            "standalone direct-load failure must not blame absent AttachedToPool, got: {message}"
        );
        assert!(
            message.contains("Pump") && message.contains("PermanentSpa1Pump"),
            "standalone direct-load failure must report the direct pump path and pump id, got: {message}"
        );
        assert!(specs.is_empty());
    }

    #[test]
    fn permanent_spa_with_no_load_source_reports_distinct_error_through_public_resolver() {
        let empty_spa = parse_building(&pool_document(
            "<Spas><PermanentSpa><SystemIdentifier id=\"EmptySpa1\"/></PermanentSpa></Spas>",
        ))
        .expect("parse building");
        let err = super::super::equipment::resolve_equipment(
            &empty_spa,
            None,
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("an empty PermanentSpa must fail closed without blaming AttachedToPool");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "PermanentSpa",
                    system_kind: "PermanentSpa",
                    ..
                }
            ),
            "expected InvalidField on PermanentSpa, got: {err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("EmptySpa1") && message.contains("declares no load source"),
            "error must name EmptySpa1 and report no load source, got: {message}"
        );
        assert!(
            !message.contains("PermanentSpa/AttachedToPool"),
            "empty spa error must not report the AttachedToPool path, got: {message}"
        );

        let missing_ref = parse_building(&pool_document(
            "<Spas><PermanentSpa><SystemIdentifier id=\"AttachedSpa1\"/>\
             <AttachedToPool idref=\"MissingPool\"/></PermanentSpa></Spas>",
        ))
        .expect("parse building");
        let ref_err = super::super::equipment::resolve_equipment(
            &missing_ref,
            None,
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("an unresolved AttachedToPool idref must fail closed");
        assert!(
            matches!(
                ref_err,
                HpxmlError::InvalidField {
                    path: "PermanentSpa/AttachedToPool",
                    system_kind: "PermanentSpa",
                    ..
                }
            ),
            "expected InvalidField on PermanentSpa/AttachedToPool, got: {ref_err:?}"
        );
        let ref_message = ref_err.to_string();
        assert!(
            ref_message.contains("AttachedSpa1")
                && ref_message.contains("MissingPool")
                && ref_message.contains("AttachedToPool"),
            "unresolved attachment error must name spa, idref, and AttachedToPool, got: {ref_message}"
        );
    }

    #[test]
    fn permanent_spa_unresolved_idref_errors() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Spas>
                <PermanentSpa>
                  <AttachedToPool idref="MissingPool"/>
                </PermanentSpa>
              </Spas>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        // An idref that resolves to nothing is an input defect naming the
        // spa and the idref: the pre-fix code skipped the spa
        // silently and the home lost its spa loads.
        let err = resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("an unresolvable AttachedToPool idref must fail the resolve");
        let message = err.to_string();
        assert!(
            message.contains("MissingPool"),
            "the error must name the idref, got: {message}"
        );
        assert!(
            message.contains("AttachedToPool"),
            "the error must name the field, got: {message}"
        );
    }

    #[test]
    fn no_spas_element_resolves_without_error() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        assert!(
            specs.iter().all(|s| s.name != "Pool Pump"
                && s.name != "Pool Heater"
                && s.name != "Spa Pump"
                && s.name != "Spa Heater"),
            "no pool/spa specs should be created when XML has no pool/spa elements"
        );
    }

    #[test]
    fn unrecognized_pool_type_is_warned_and_treated_as_unknown() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>volcanic</Type>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>100.0</Value>
                      </Load>
                    </PoolPump>
                  </PoolPumps>
                </Pool>
              </Pools>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut warnings,
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Pool Pump")
            .expect("Pool Pump spec should still be created for unrecognized Type");
        assert_eq!(pump.fuel_type, FuelType::Electric);
        assert_eq!(warnings.len(), 1, "got {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "hpxml");
        assert!(
            warnings[0].message.contains("volcanic") && warnings[0].message.contains("Pool"),
            "the warning must name the value and the element, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn valid_pool_type_in_ground_is_accepted() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>in ground</Type>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>100.0</Value>
                      </Load>
                    </PoolPump>
                  </PoolPumps>
                </Pool>
              </Pools>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut warnings,
        )
        .expect("the pool and spa loads must resolve");

        assert!(specs.iter().any(|s| s.name == "Pool Pump"));
        assert!(
            warnings.is_empty(),
            "a recognized pool type must stay silent, got {warnings:?}"
        );
    }

    /// An absent `<Type>` is not an unrecognized value: there is nothing to
    /// correct, so no structured warning is due, for a pool or a hot tub.
    #[test]
    fn absent_pool_and_hot_tub_types_emit_no_warning() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>100.0</Value>
                      </Load>
                    </PoolPump>
                  </PoolPumps>
                </Pool>
              </Pools>
              <HotTubs>
                <HotTub>
                  <HotTubPumps>
                    <HotTubPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>100.0</Value>
                      </Load>
                    </HotTubPump>
                  </HotTubPumps>
                </HotTub>
              </HotTubs>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            resolve_pool_and_spa_loads(
                &building.details_xml,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the pool and spa loads must resolve");
        });

        assert!(specs.iter().any(|s| s.name == "Pool Pump"));
        assert!(specs.iter().any(|s| s.name == "Spa Pump"));
        assert!(warnings.is_empty(), "got {warnings:?}");
        assert!(
            log.is_empty(),
            "an absent Type has nothing to correct and stays silent, got:\n{log}"
        );
    }

    /// The same rule applies to a hot tub's `<Type>`.
    #[test]
    fn unrecognized_hot_tub_type_warns_and_is_treated_as_unknown() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <HotTubs>
                <HotTub>
                  <Type>lagoon</Type>
                  <HotTubPumps>
                    <HotTubPump>
                      <Load>
                        <Units>kWh/year</Units>
                        <Value>100.0</Value>
                      </Load>
                    </HotTubPump>
                  </HotTubPumps>
                </HotTub>
              </HotTubs>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut warnings,
        )
        .expect("the pool and spa loads must resolve");

        assert!(specs.iter().any(|s| s.name == "Spa Pump"));
        assert_eq!(warnings.len(), 1, "got {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "hpxml");
        assert!(
            warnings[0].message.contains("lagoon") && warnings[0].message.contains("HotTub"),
            "the warning must name the value and the element, got: {}",
            warnings[0].message
        );
    }

    #[test]
    fn pool_pump_with_watt_units_converts_to_kwh_year() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>unknown</Type>
                  <PoolPumps>
                    <PoolPump>
                      <Load>
                        <Units>W</Units>
                        <Value>1000.0</Value>
                      </Load>
                    </PoolPump>
                  </PoolPumps>
                </Pool>
              </Pools>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let pump = specs
            .iter()
            .find(|s| s.name == "Pool Pump")
            .expect("Pool Pump spec should exist");
        let annual_j = pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .expect("annual_electric_j should be present");
        // 1000 W * 8760 / 1000 = 8760 kWh/year, held in joules
        assert!((annual_j - 8760.0 * 3.6e6).abs() < 0.01);
    }

    #[test]
    fn pool_heater_with_btuh_units_converts_to_therm_year() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>unknown</Type>
                  <Heater>
                    <Load>
                      <Units>Btuh</Units>
                      <Value>100000.0</Value>
                    </Load>
                  </Heater>
                </Pool>
              </Pools>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("the pool and spa loads must resolve");

        let heater = specs
            .iter()
            .find(|s| s.name == "Pool Heater")
            .expect("Pool Heater spec should exist");
        assert_eq!(heater.fuel_type, FuelType::Gas);
        let annual_gas_j = heater
            .parameters
            .get("annual_gas_j")
            .and_then(|v| v.as_f64())
            .expect("annual_gas_j should be present");
        // 100000 Btuh * 8760 / 100000 = 8760 therms/year, held in joules
        // through the HARES therm.
        let therms = uom::si::f64::Energy::new::<uom::si::energy::joule>(annual_gas_j)
            .get::<hares_types::si_units::energy::therm>();
        assert!((therms - 8760.0).abs() < 0.01);
    }

    /// A valid fuel annual `Load` on a pool or hot-tub heater resolves to
    /// `annual_gas_j` without emitting an electric-unit warning.
    #[test]
    fn gas_heaters_with_annual_fuel_loads_emit_no_warning() {
        let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                  <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Pools>
                <Pool>
                  <Type>unknown</Type>
                  <Heater>
                    <Load><Units>therm/year</Units><Value>500.0</Value></Load>
                  </Heater>
                </Pool>
              </Pools>
              <HotTubs>
                <HotTub>
                  <Type>unknown</Type>
                  <Heater>
                    <Load><Units>Btuh</Units><Value>100000.0</Value></Load>
                  </Heater>
                </HotTub>
              </HotTubs>
            </BuildingDetails>
          </Building>
        </HPXML>"#;

        let building = parse_building(xml).expect("parse building");
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        let log = captured_warnings(|| {
            resolve_pool_and_spa_loads(
                &building.details_xml,
                &DefaultsStore::empty(),
                &mut specs,
                &mut warnings,
            )
            .expect("the pool and spa loads must resolve");
        });

        let pool_heater = specs
            .iter()
            .find(|s| s.name == "Pool Heater")
            .expect("Pool Heater spec");
        assert_eq!(pool_heater.fuel_type, FuelType::Gas);
        assert!(pool_heater.parameters.contains_key("annual_gas_j"));

        let spa_heater = specs
            .iter()
            .find(|s| s.name == "Spa Heater")
            .expect("Spa Heater spec");
        assert_eq!(spa_heater.fuel_type, FuelType::Gas);
        assert!(spa_heater.parameters.contains_key("annual_gas_j"));

        assert!(warnings.is_empty(), "got {warnings:?}");
        assert!(
            log.is_empty(),
            "a valid fuel load stays silent, got:\n{log}"
        );
    }

    /// Wrap a `<BuildingDetails>` body in the standard summary a pool or hot
    /// tub needs.
    fn pool_document(body: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
              <Building><BuildingDetails>
                <BuildingSummary>
                  <Site><SiteType>suburban</SiteType></Site>
                  <BuildingConstruction>
                    <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
                    <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
                    <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    <NumberofBedrooms>3</NumberofBedrooms>
                  </BuildingConstruction>
                </BuildingSummary>
                <Enclosure><Walls /></Enclosure>
                {body}
              </BuildingDetails></Building>
            </HPXML>"#
        )
    }

    #[test]
    fn malformed_annual_load_fails_pool_resolution() {
        let body = "<Pools><Pool><Type>unknown</Type><PoolPumps><PoolPump>\
                    <SystemIdentifier id=\"pump1\"/>\
                    <Load><Units>kWh/year</Units><Value>not-a-number</Value></Load>\
                    </PoolPump></PoolPumps></Pool></Pools>";
        let building = parse_building(&pool_document(body)).expect("parse building");
        let mut specs = Vec::new();
        let err = resolve_pool_and_spa_loads(
            &building.details_xml,
            &DefaultsStore::empty(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect_err("a malformed annual load must fail the pool resolve");
        let message = err.to_string();
        assert!(
            matches!(err, HpxmlError::Parse(_))
                && message.contains("Load")
                && message.contains("Value")
                && message.contains("pump1")
                && message.contains("not-a-number"),
            "the error must name the annual-load element, enclosing system pump1, and raw text, got: {message}"
        );
    }

    /// A malformed, non-finite or negative `UsageMultiplier` on any pool,
    /// hot-tub or spa pump/heater fails the resolve with an `InvalidField`
    /// naming the system, rather than silently falling back to 1.0.
    #[test]
    fn pool_and_spa_usage_multiplier_rejects_invalid_values() {
        let cases: &[(&str, &str)] = &[
            (
                "Pool Pump",
                "<Pools><Pool><Type>unknown</Type><PoolPumps><PoolPump>\
                 <Load><Units>kWh/year</Units><Value>2700</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </PoolPump></PoolPumps></Pool></Pools>",
            ),
            // Current HPXML uses the generic Pump element for both pools
            // and hot tubs; the older class-specific spellings remain valid.
            (
                "Pool Pump",
                "<Pools><Pool><Type>unknown</Type><Pumps><Pump>\
                 <Load><Units>kWh/year</Units><Value>2700</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Pump></Pumps></Pool></Pools>",
            ),
            (
                "Spa Pump",
                "<HotTubs><HotTub><Type>unknown</Type><Pumps><Pump>\
                 <Load><Units>kWh/year</Units><Value>1000</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Pump></Pumps></HotTub></HotTubs>",
            ),
            (
                "Pool Heater",
                "<Pools><Pool><Type>unknown</Type><Heater>\
                 <Load><Units>therm/year</Units><Value>500</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Heater></Pool></Pools>",
            ),
            (
                "Spa Pump",
                "<HotTubs><HotTub><Type>unknown</Type><HotTubPumps><HotTubPump>\
                 <Load><Units>kWh/year</Units><Value>1000</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </HotTubPump></HotTubPumps></HotTub></HotTubs>",
            ),
            (
                "Spa Heater",
                "<HotTubs><HotTub><Type>unknown</Type><Heater>\
                 <Load><Units>therm/year</Units><Value>500</Value></Load>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Heater></HotTub></HotTubs>",
            ),
            // A missing annual load must not let a present malformed
            // multiplier bypass validation through the equipment skip.
            (
                "Pool Pump",
                "<Pools><Pool><Type>unknown</Type><PoolPumps><PoolPump>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </PoolPump></PoolPumps></Pool></Pools>",
            ),
            (
                "Pool Heater",
                "<Pools><Pool><Type>unknown</Type><Heater>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Heater></Pool></Pools>",
            ),
            (
                "Spa Pump",
                "<HotTubs><HotTub><Type>unknown</Type><HotTubPumps><HotTubPump>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </HotTubPump></HotTubPumps></HotTub></HotTubs>",
            ),
            (
                "Spa Heater",
                "<HotTubs><HotTub><Type>unknown</Type><Heater>\
                 <extension><UsageMultiplier>{v}</UsageMultiplier></extension>\
                 </Heater></HotTub></HotTubs>",
            ),
        ];
        for (system_kind, template) in cases {
            for value in ["abc", "NaN", "-1"] {
                let body = template.replace("{v}", value);
                let building = parse_building(&pool_document(&body)).expect("parse building");
                let mut specs = Vec::new();
                let err = resolve_pool_and_spa_loads(
                    &building.details_xml,
                    &DefaultsStore::empty(),
                    &mut specs,
                    &mut Vec::new(),
                )
                .expect_err("an invalid multiplier must fail the resolve");
                assert!(
                    matches!(
                        err,
                        HpxmlError::InvalidField { system_kind: got, .. } if got == *system_kind
                    ),
                    "{system_kind}: expected InvalidField naming the system, got {err:?}"
                );
            }
        }
    }
}
