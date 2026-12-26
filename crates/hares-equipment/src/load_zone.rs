//! The zone a scheduled or event-driven load gives its heat to.

use hares_types::{EndUse, EnvironmentState, HaresError, ZoneId, ZoneMapError, ZoneRole};

use crate::EquipmentConfig;
use crate::config::KEY_ZONE_ID;
use crate::schedule_helpers::parse_u16;

/// Resolves a load's zone once its gain fractions are known.
///
/// An explicit `zone_id` names the zone. EV charging, and a load named
/// exterior or outdoor without one, release their heat outside the building
/// and have no zone. Any other load takes the zone of the role its name
/// implies (garage, basement, crawlspace or attic, else the conditioned
/// zone) from the dwelling's zone map.
///
/// # Errors
///
/// A malformed `zone_id`; a load that gives heat to a zone (`gives_zone_heat`)
/// with no zone to give it to; a zone that is not one of the environment's
/// zones, whose heat would otherwise be dropped every step. Each names the
/// load.
pub(crate) fn resolve_load_zone(
    config: &EquipmentConfig,
    end_use: &EndUse,
    gives_zone_heat: bool,
    env: &EnvironmentState,
) -> crate::Result<Option<ZoneId>> {
    if *end_use == EndUse::EV {
        return Ok(None);
    }
    let name = config.name.to_ascii_lowercase();
    let zone = match parse_u16(config, KEY_ZONE_ID)? {
        Some(id) => Some(ZoneId(id)),
        None if name.contains("exterior") || name.contains("outdoor") => None,
        None => {
            let role = role_from_name(&name);
            let zone = match config.zone_map.as_ref() {
                None => None,
                Some(map) => match map.require(role, "zone load routing") {
                    Ok(zone) => Some(zone),
                    Err(ZoneMapError::MissingZoneRole { .. }) => None,
                    Err(err) => {
                        return Err(HaresError::Equipment(format!("{}: {err}", config.name)));
                    }
                },
            };
            if zone.is_none() && gives_zone_heat {
                return Err(HaresError::Equipment(format!(
                    "{}: gives heat to its {role} zone, but the dwelling has no {role} zone \
                     (no zone_id and no zone map entry)",
                    config.name
                )));
            }
            zone
        }
    };
    if let Some(zone) = zone
        && !env.zones.iter().any(|z| z.id == zone)
    {
        return Err(HaresError::Equipment(format!(
            "{}: assigned zone {zone:?} not found in environment state",
            config.name
        )));
    }
    Ok(zone)
}

fn role_from_name(name_lower: &str) -> ZoneRole {
    if name_lower.contains("garage") {
        ZoneRole::Garage
    } else if name_lower.contains("basement") {
        ZoneRole::Basement
    } else if name_lower.contains("crawlspace") {
        ZoneRole::Crawlspace
    } else if name_lower.contains("attic") {
        ZoneRole::Attic
    } else {
        ZoneRole::Indoor
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::{FixedOffset, TimeZone};

    use hares_types::{
        Conditioning, DomainSlots, ElectricalSummary, EndUse, EnvironmentState, GridState,
        PriceSignal, SpaceKind, WeatherState, ZoneId, ZoneKey, ZoneMap, ZoneRecord, ZoneState,
    };

    use super::resolve_load_zone;
    use crate::EquipmentConfig;

    fn environment() -> EnvironmentState {
        EnvironmentState {
            zones: vec![
                ZoneState::new(ZoneId(1), 21.0, 0.008, 200.0),
                ZoneState::new(ZoneId(2), 21.0, 0.008, 200.0),
            ],
            weather: WeatherState::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            domains: DomainSlots::default(),
            schedule_row: None,
            unavailable_periods: Default::default(),
            ambient_other_space_c: Default::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::seconds(60),
            price_signal: PriceSignal::default(),
            electrical: ElectricalSummary::default(),
            dst_offset_secs: 0,
        }
    }

    fn load_config(name: &str, map: ZoneMap) -> EquipmentConfig {
        let mut config = EquipmentConfig::raw(name.to_string(), name.to_string(), HashMap::new());
        config.zone_map = Some(map);
        config
    }

    fn indoor_record(id: u16, key: &str) -> ZoneRecord {
        ZoneRecord::new(
            ZoneId(id),
            ZoneKey::from(key),
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        )
    }

    #[test]
    fn resolve_load_zone_fails_closed_on_ambiguous_indoor_role() {
        let mut map = ZoneMap::new();
        map.insert(indoor_record(1, "living_a"))
            .expect("unique zone");
        map.insert(indoor_record(2, "living_b"))
            .expect("unique zone");
        let config = load_config("Cooking Range", map);
        let err = resolve_load_zone(&config, &EndUse::PLUG_LOADS, true, &environment())
            .expect_err("an ambiguous indoor role must fail closed");
        let text = err.to_string();
        assert!(text.contains("ambiguous zone role Indoor"), "{text}");
        assert!(text.contains("zone load routing"), "{text}");
        assert!(text.contains("ZoneId(1)"), "{text}");
        assert!(text.contains("ZoneId(2)"), "{text}");
    }

    #[test]
    fn resolve_load_zone_uses_the_unique_indoor_zone() {
        let mut map = ZoneMap::new();
        map.insert(indoor_record(1, "living")).expect("unique zone");
        let config = load_config("Cooking Range", map);
        assert_eq!(
            resolve_load_zone(&config, &EndUse::PLUG_LOADS, true, &environment())
                .expect("unique indoor role resolves"),
            Some(ZoneId(1))
        );
    }
}
