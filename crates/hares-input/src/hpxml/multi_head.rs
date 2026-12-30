//! HPXML `<HeatPump><extension><MultiHeadMiniSplit>` parsing.
//!
//! The extension lives under the existing `Building.details_xml` tree: no
//! `Building` fields and no `hpxml/building.rs` edits. Shared raw parameter
//! vocabulary, validation, and resolution live in `multi_head_spec`.

use serde_json::{Map, Value, json};

use hares_equipment::{
    CapacityAllocationPolicy, CondenserType, HvacSetpointConfig, ModePriority,
    MultispeedOutdoorAxisConfig, VrfSysCurveAxisConfig,
};
use hares_types::{FuelType, Warning, ZoneKey};

use super::HpxmlError;
use super::building::{Building, ValueKind, XmlNode, parse_value_with_units};
use super::elements::*;
use super::equipment::EquipmentSpec;
use super::hvac_values::{EfficiencyChannel, HvacSystem};
use super::resolve_hvac::{
    insert_autosizing_params, insert_capacity_param, insert_efficiency_params,
    schedule_source_from_params, set_speed_fallback, static_setpoint_from_source,
    validate_non_negative_hpxml_power,
};
use super::validation::ValidationError;
use super::xml_helpers::{child_f64, child_f64_in_system, child_text, element_id};
use super::zone_controls::{
    apply_building_setpoint_profiles, collect_zone_hvac_controls, parse_hvac_setpoint_params,
    resolve_equipment_zone,
};
use crate::defaults::DefaultsStore;
use crate::hvac_rating::HvacRating;

pub use super::multi_head_spec::{
    MULTI_HEAD_MINI_SPLIT_NAME, MultiHeadSpecHead, is_multi_head_mini_split,
    multi_head_axis_pending, multi_head_axis_rated_capacity, multi_head_pending_axes,
    multi_head_spec_heads, resolve_multi_head_spec_with_defaults,
};
pub(crate) use super::multi_head_spec::{
    RawHead, RawMultispeedAxis, RawOutdoorAxis, RawRatingAxis, build_multi_head_typed_config,
    raw_axis_from_value, raw_heads_from_params, resolve_multispeed_outdoor_axis,
    validate_raw_multi_head_config,
};

fn reject_unknown_children(
    node: &XmlNode,
    allowed: &[&'static HpxmlElement],
    context: &str,
    system_id: &str,
) -> Result<(), HpxmlError> {
    for child in &node.children {
        if !allowed.iter().any(|element| element.name == child.name) {
            return Err(HpxmlError::Parse(
                format!(
                    "HeatPump '{system_id}': unknown element <{}> under {context}",
                    child.name
                )
                .into(),
            ));
        }
    }
    Ok(())
}

fn setpoint_config_from_params(
    params: &Map<String, Value>,
) -> Result<HvacSetpointConfig, HpxmlError> {
    let heating_source =
        schedule_source_from_params(MULTI_HEAD_MINI_SPLIT_NAME, params, "heating")?;
    let cooling_source =
        schedule_source_from_params(MULTI_HEAD_MINI_SPLIT_NAME, params, "cooling")?;
    Ok(HvacSetpointConfig {
        heating_setpoint_c: static_setpoint_from_source(&heating_source),
        heating_setpoint_source: heating_source,
        cooling_setpoint_c: static_setpoint_from_source(&cooling_source),
        cooling_setpoint_source: cooling_source,
        ..HvacSetpointConfig::default()
    })
}

fn profile_map(profile: &[(String, Value)]) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in profile {
        map.insert(key.clone(), value.clone());
    }
    map
}

fn global_control_params_for_building(
    building: &Building,
) -> Result<Map<String, Value>, HpxmlError> {
    let mut params = Map::new();
    for (key, value) in parse_hvac_setpoint_params(&building.details_xml)? {
        params.insert(key, value);
    }
    params.insert(
        "hvac_controller".to_string(),
        json!(super::xml_helpers::parse_connected_device(
            &building.details_xml
        )?),
    );
    apply_building_setpoint_profiles(building, &mut params, true, true)?;
    Ok(params)
}

fn building_head_control_params(
    building: &Building,
    zone_key: &ZoneKey,
) -> Result<Map<String, Value>, HpxmlError> {
    match collect_zone_hvac_controls(building, &building.details_xml)? {
        super::zone_controls::ZoneHvacControls::ExplicitPerZone(profiles) => {
            let profile = profiles.get(zone_key).ok_or_else(|| {
                HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "head zone '{zone_key}' has no explicit HVACControl profile; a multi-zone control set must bind every head zone"
                    ),
                ))
            })?;
            Ok(profile_map(profile))
        }
        super::zone_controls::ZoneHvacControls::LegacyGlobal => {
            global_control_params_for_building(building)
        }
        super::zone_controls::ZoneHvacControls::ManifestReplacedEmpty => Ok(Map::new()),
    }
}

/// Resolve the building control fallback for one manifest-declared head.
/// Explicit multi-zone controls must bind every head zone; otherwise the
/// legacy global/building control path supplies the head's setpoints.
pub(crate) fn building_head_setpoint(
    building: &Building,
    zone_key: &ZoneKey,
) -> Result<HvacSetpointConfig, HpxmlError> {
    setpoint_config_from_params(&building_head_control_params(building, zone_key)?)
}

/// Controller and reconciliation metadata aggregated across the composite's
/// canonical head zones.
///
/// With one building-level control profile the global declaration is read
/// once (never duplicated per head). With per-zone profiles every head zone's
/// reconciliation records are concatenated in canonical order and every
/// head's controller declaration must agree, failing closed on a conflict.
pub(crate) fn building_composite_control_metadata(
    building: &Building,
    ordered_zone_keys: &[ZoneKey],
) -> Result<(Option<Value>, Option<Value>), HpxmlError> {
    match collect_zone_hvac_controls(building, &building.details_xml)? {
        super::zone_controls::ZoneHvacControls::LegacyGlobal => {
            let params = global_control_params_for_building(building)?;
            return Ok((
                params.get("hvac_controller").cloned(),
                params.get("setpoints_reconciled").cloned(),
            ));
        }
        super::zone_controls::ZoneHvacControls::ManifestReplacedEmpty => {
            return Ok((None, None));
        }
        super::zone_controls::ZoneHvacControls::ExplicitPerZone(_) => {}
    }
    let mut controller: Option<(ZoneKey, hares_types::HvacControllerMetadata)> = None;
    let mut reconciled: Vec<Value> = Vec::new();
    for zone_key in ordered_zone_keys {
        let params = building_head_control_params(building, zone_key)?;
        let head_controller: hares_types::HvacControllerMetadata = match params
            .get("hvac_controller")
        {
            Some(value) => serde_json::from_value(value.clone()).map_err(|err| {
                HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "head zone '{zone_key}' has an invalid hvac_controller declaration: {err}"
                    ),
                ))
            })?,
            None => hares_types::HvacControllerMetadata::default(),
        };
        match &controller {
            Some((first_zone, first)) if *first != head_controller => {
                return Err(HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "head zones '{first_zone}' and '{zone_key}' declare conflicting hvac_controller metadata; a composite exposes one controller"
                    ),
                )));
            }
            Some(_) => {}
            None => controller = Some((zone_key.clone(), head_controller)),
        }
        if let Some(Value::Array(records)) = params.get("setpoints_reconciled") {
            reconciled.extend(records.iter().cloned());
        }
    }
    let controller_value = controller
        .map(|(_, metadata)| {
            serde_json::to_value(metadata).map_err(|err| {
                HpxmlError::Parse(format!("hvac_controller serialization failed: {err}").into())
            })
        })
        .transpose()?;
    let reconciled_value = (!reconciled.is_empty()).then_some(Value::Array(reconciled));
    Ok((controller_value, reconciled_value))
}

/// The setpoint configuration one head receives from a zone control profile.
pub(crate) fn head_setpoint_from_profile(
    profile: &[(String, Value)],
) -> Result<HvacSetpointConfig, HpxmlError> {
    setpoint_config_from_params(&profile_map(profile))
}

/// Parse the HPXML `<HeatPump><extension><MultiHeadMiniSplit>` declaration and
/// push one resolved `Multi Head Mini Split` spec.
pub(crate) fn resolve_multi_head_heat_pump(
    building: &Building,
    heat_pump: &XmlNode,
    system: &HvacSystem,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
    specs: &mut Vec<EquipmentSpec>,
) -> Result<(), HpxmlError> {
    let system_id = system
        .id
        .clone()
        .or_else(|| element_id(heat_pump))
        .unwrap_or_else(|| MULTI_HEAD_MINI_SPLIT_NAME.to_string());
    let heat_pump_type = child_text(heat_pump, &HEAT_PUMP_TYPE)
        .ok_or_else(|| {
            HpxmlError::Parse("HeatPump is missing required HeatPumpType element".into())
        })?
        .to_ascii_lowercase();
    if heat_pump_type != "mini-split" {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': a MultiHeadMiniSplit extension requires HeatPumpType 'mini-split', got '{heat_pump_type}'"
            )
            .into(),
        ));
    }
    if let Some(raw) = child_text(heat_pump, &COMPRESSOR_TYPE)
        && !raw.trim().eq_ignore_ascii_case("variable speed")
    {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': a MultiHeadMiniSplit requires CompressorType 'variable speed', got '{raw}'"
            )
            .into(),
        ));
    }
    if system.backup_heating_capacity_w.is_some()
        || child_text(heat_pump, &BACKUP_SYSTEM_FUEL).is_some()
        || child_text(heat_pump, &BACKUP_TYPE).is_some()
    {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': a MultiHeadMiniSplit does not support integrated backup heating in v1"
            )
            .into(),
        ));
    }
    if heat_pump.child(&ATTACHED_TO_ZONE).is_some() {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': a MultiHeadMiniSplit extension declares head zones; a parent AttachedToZone conflicts with the head bindings"
            )
            .into(),
        ));
    }
    for (axis, fraction, path) in [
        (
            "heating",
            system.fraction_heat_load_served,
            "HeatPump/FractionHeatLoadServed",
        ),
        (
            "cooling",
            system.fraction_cool_load_served,
            "HeatPump/FractionCoolLoadServed",
        ),
    ] {
        if let Some(fraction) = fraction
            && (!fraction.is_finite() || (fraction - 1.0).abs() > 1e-9)
        {
            return Err(HpxmlError::Parse(
                format!(
                    "HeatPump '{system_id}': a MultiHeadMiniSplit is a full-service composite and does not support parent {axis} load fraction {path} {fraction}; declare per-head fractions instead"
                )
                .into(),
            ));
        }
    }
    if heat_pump.child(&MINIMUM_CAPACITY).is_some() {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': parent MinimumCapacity is not supported with a MultiHeadMiniSplit extension"
            )
            .into(),
        ));
    }
    let extension = heat_pump.child(&EXTENSION).ok_or_else(|| {
        HpxmlError::Parse(format!("HeatPump '{system_id}': missing extension").into())
    })?;
    let mh = extension.child(&MULTI_HEAD_MINI_SPLIT).ok_or_else(|| {
        HpxmlError::Parse(format!("HeatPump '{system_id}': missing MultiHeadMiniSplit").into())
    })?;
    reject_unknown_children(
        mh,
        &[
            &MODE_PRIORITY,
            &MIN_MODE_SWITCH_TIME_SECONDS,
            &CAPACITY_ALLOCATION_POLICY,
            &PAN_HEATER_WATTS,
            &PAN_HEATER_TEMP_C,
            &PIPING_CORRECTION_FACTOR_COOLING,
            &PIPING_CORRECTION_FACTOR_HEATING,
            &MASTER_HEAD,
            &INDOOR_HEADS,
        ],
        "MultiHeadMiniSplit",
        &system_id,
    )?;

    let mode_priority_text = child_text(mh, &MODE_PRIORITY);
    let mode_priority = match mode_priority_text.as_deref() {
        None => ModePriority::LoadPriority,
        Some(raw) => match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "")
            .as_str()
        {
            "loadpriority" => ModePriority::LoadPriority,
            "zonecountpriority" => ModePriority::ZoneCountPriority,
            "masterzone" => {
                let master = mh.child(&MASTER_HEAD).ok_or_else(|| {
                    HpxmlError::Parse(
                        format!(
                            "HeatPump '{system_id}': ModePriority MasterZone requires a MasterHead element"
                        )
                        .into(),
                    )
                })?;
                let idref = master
                    .attrs
                    .get("idref")
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                if idref.is_empty() {
                    return Err(HpxmlError::Parse(
                        format!("HeatPump '{system_id}': MasterHead has no idref").into(),
                    ));
                }
                ModePriority::MasterZone {
                    master_head_id: idref.to_string(),
                }
            }
            other => {
                return Err(HpxmlError::Parse(
                    format!("HeatPump '{system_id}': unknown ModePriority '{other}'").into(),
                ));
            }
        },
    };
    if !matches!(mode_priority, ModePriority::MasterZone { .. })
        && let Some(master) = mh.child(&MASTER_HEAD)
    {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': MasterHead idref '{}' is only valid with ModePriority MasterZone",
                master.attrs.get("idref").map(String::as_str).unwrap_or("")
            )
            .into(),
        ));
    }
    let min_mode_switch_time_s = child_f64(mh, &MIN_MODE_SWITCH_TIME_SECONDS)?
        .unwrap_or(hares_equipment::hvac::multi_head::config::DEFAULT_MIN_MODE_SWITCH_TIME_S);
    let capacity_allocation_policy = match child_text(mh, &CAPACITY_ALLOCATION_POLICY) {
        None => CapacityAllocationPolicy::WaterFilling,
        Some(raw) => match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "")
            .as_str()
        {
            "waterfilling" => CapacityAllocationPolicy::WaterFilling,
            "priorityorder" => CapacityAllocationPolicy::PriorityOrder,
            "prorata" => CapacityAllocationPolicy::ProRata,
            other => {
                return Err(HpxmlError::Parse(
                    format!("HeatPump '{system_id}': unknown CapacityAllocationPolicy '{other}'")
                        .into(),
                ));
            }
        },
    };
    let pan_heater_w = child_f64(mh, &PAN_HEATER_WATTS)?
        .unwrap_or(hares_equipment::hvac::multi_head::config::DEFAULT_PAN_HEATER_W);
    let pan_heater_temp_c = child_f64(mh, &PAN_HEATER_TEMP_C)?
        .unwrap_or(hares_equipment::hvac::multi_head::config::DEFAULT_PAN_HEATER_TEMP_C);
    let piping_correction_factor_cooling =
        child_f64(mh, &PIPING_CORRECTION_FACTOR_COOLING)?.unwrap_or(1.0);
    let piping_correction_factor_heating =
        child_f64(mh, &PIPING_CORRECTION_FACTOR_HEATING)?.unwrap_or(1.0);

    let indoor_heads = mh.child(&INDOOR_HEADS).ok_or_else(|| {
        HpxmlError::Parse(
            format!("HeatPump '{system_id}': MultiHeadMiniSplit is missing IndoorHeads").into(),
        )
    })?;
    reject_unknown_children(indoor_heads, &[&INDOOR_HEAD], "IndoorHeads", &system_id)?;
    let head_nodes: Vec<&XmlNode> = indoor_heads.children_named(&INDOOR_HEAD).collect();
    if head_nodes.len() < 2 {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': MultiHeadMiniSplit requires at least two indoor heads; got {}",
                head_nodes.len()
            )
            .into(),
        ));
    }

    let zone_controls = collect_zone_hvac_controls(building, &building.details_xml)?;
    let global_control_params = if matches!(
        zone_controls,
        super::zone_controls::ZoneHvacControls::LegacyGlobal
    ) {
        Some(global_control_params_for_building(building)?)
    } else {
        None
    };

    let parent_shr = child_f64(heat_pump, &COOLING_SENSIBLE_HEAT_FRACTION)?;
    let mut parsed_heads: Vec<(u16, RawHead)> = Vec::with_capacity(head_nodes.len());
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut seen_zones = std::collections::BTreeSet::new();
    for head_node in &head_nodes {
        reject_unknown_children(
            head_node,
            &[
                &SYSTEM_IDENTIFIER,
                &ATTACHED_TO_ZONE,
                &COOLING_CAPACITY,
                &HEATING_CAPACITY,
                &RATED_SHR,
                &FAN_POWER_WATTS,
                &FRACTION_COOL_LOAD_SERVED,
                &FRACTION_HEAT_LOAD_SERVED,
                &PRIORITY,
            ],
            "IndoorHead",
            &system_id,
        )?;
        let head_id = element_id(head_node).ok_or_else(|| HpxmlError::MissingField {
            path: "MultiHeadMiniSplit/IndoorHeads/IndoorHead/SystemIdentifier",
            system_kind: "HeatPump",
            system_id: system_id.clone(),
            reason: "each indoor head requires a unique SystemIdentifier/@id",
        })?;
        if !seen_ids.insert(head_id.clone()) {
            return Err(HpxmlError::Parse(
                format!("HeatPump '{system_id}': duplicate indoor head id '{head_id}'").into(),
            ));
        }
        let head_label = format!("IndoorHead '{head_id}'");
        if head_node.child(&ATTACHED_TO_ZONE).is_none() {
            return Err(HpxmlError::MissingField {
                path: "MultiHeadMiniSplit/IndoorHeads/IndoorHead/AttachedToZone",
                system_kind: "HeatPump",
                system_id: system_id.clone(),
                reason: "each indoor head requires an explicit AttachedToZone idref",
            });
        }
        let (head_zone_id, head_zone_key) =
            resolve_equipment_zone(building, head_node, &head_label, true)?;
        let (Some(head_zone_id), Some(zone_key)) = (head_zone_id, head_zone_key) else {
            return Err(HpxmlError::MissingField {
                path: "MultiHeadMiniSplit/IndoorHeads/IndoorHead/AttachedToZone",
                system_kind: "HeatPump",
                system_id: system_id.clone(),
                reason: "each indoor head requires an explicit AttachedToZone idref",
            });
        };
        if !seen_zones.insert(zone_key.clone()) {
            return Err(HpxmlError::Parse(
                format!(
                    "HeatPump '{system_id}': duplicate head zone '{zone_key}' across indoor heads"
                )
                .into(),
            ));
        }

        let read_capacity = |element: &'static HpxmlElement,
                             label: &'static str|
         -> Result<Option<f64>, HpxmlError> {
            let Some(capacity) =
                parse_value_with_units(head_node.child(element), ValueKind::Power)?
            else {
                return Ok(None);
            };
            if !capacity.is_finite() || capacity <= 0.0 {
                return Err(HpxmlError::InvalidField {
                    path: label,
                    system_kind: "HeatPump",
                    system_id: system_id.clone(),
                    value_received: capacity.to_string(),
                    reason: "a head capacity must be finite and positive".into(),
                });
            }
            Ok(Some(capacity))
        };
        let heating_capacity_w =
            read_capacity(&HEATING_CAPACITY, "HeatPump/IndoorHead/HeatingCapacity")?;
        let cooling_capacity_w =
            read_capacity(&COOLING_CAPACITY, "HeatPump/IndoorHead/CoolingCapacity")?;
        let rated_shr = match child_f64(head_node, &RATED_SHR)? {
            Some(value) => value,
            None => parent_shr.ok_or_else(|| HpxmlError::MissingField {
                path: "MultiHeadMiniSplit/IndoorHeads/IndoorHead/RatedSHR",
                system_kind: "HeatPump",
                system_id: system_id.clone(),
                reason: "an indoor head requires RatedSHR or a parent CoolingSensibleHeatFraction",
            })?,
        };
        if !rated_shr.is_finite() || rated_shr <= 0.0 || rated_shr > 1.0 {
            return Err(HpxmlError::InvalidField {
                path: "HeatPump/IndoorHead/RatedSHR",
                system_kind: "HeatPump",
                system_id: system_id.clone(),
                value_received: rated_shr.to_string(),
                reason: "RatedSHR must be finite in (0, 1]".into(),
            });
        }
        let fan_power_w =
            child_f64(head_node, &FAN_POWER_WATTS)?.ok_or_else(|| HpxmlError::MissingField {
                path: "MultiHeadMiniSplit/IndoorHeads/IndoorHead/FanPowerWatts",
                system_kind: "HeatPump",
                system_id: system_id.clone(),
                reason: "an indoor head requires FanPowerWatts",
            })?;
        validate_non_negative_hpxml_power(
            fan_power_w,
            "HeatPump/IndoorHead/FanPowerWatts",
            "HeatPump",
            &system_id,
        )?;
        let fraction_heat_load_served =
            child_f64(head_node, &FRACTION_HEAT_LOAD_SERVED)?.unwrap_or(1.0);
        let fraction_cool_load_served =
            child_f64(head_node, &FRACTION_COOL_LOAD_SERVED)?.unwrap_or(1.0);
        for (axis, fraction) in [
            ("heating", fraction_heat_load_served),
            ("cooling", fraction_cool_load_served),
        ] {
            if !fraction.is_finite()
                || !(hares_equipment::hvac::multi_head::config::HEAD_FRACTION_MIN
                    ..=hares_equipment::hvac::multi_head::config::HEAD_FRACTION_MAX)
                    .contains(&fraction)
            {
                return Err(HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "zone '{zone_key}': Multi Head Mini Split head '{head_id}' declares {axis} load fraction {fraction}; v1 requires 1.0 on both axes"
                    ),
                )));
            }
        }
        let priority = match head_node.child(&PRIORITY) {
            Some(node) => {
                let raw = node.text.trim();
                Some(raw.parse::<u32>().map_err(|_| HpxmlError::InvalidField {
                    path: "HeatPump/IndoorHead/Priority",
                    system_kind: "HeatPump",
                    system_id: system_id.clone(),
                    value_received: raw.to_string(),
                    reason: "Priority must be a non-negative integer".into(),
                })?)
            }
            None => None,
        };
        let setpoint = match &zone_controls {
            super::zone_controls::ZoneHvacControls::ExplicitPerZone(profiles) => {
                let profile = profiles.get(&zone_key).ok_or_else(|| {
                    HpxmlError::SchemaValidation(ValidationError::new(
                        "MultiHeadMiniSplit",
                        format!(
                            "head zone '{zone_key}' has no explicit HVACControl profile; a multi-zone control set must bind every head zone"
                        ),
                    ))
                })?;
                head_setpoint_from_profile(profile)?
            }
            super::zone_controls::ZoneHvacControls::LegacyGlobal => {
                let global = global_control_params
                    .as_ref()
                    .expect("global control params");
                setpoint_config_from_params(global)?
            }
            super::zone_controls::ZoneHvacControls::ManifestReplacedEmpty => {
                setpoint_config_from_params(&Map::new())?
            }
        };
        parsed_heads.push((
            head_zone_id,
            RawHead {
                head_id,
                zone_key,
                heating_capacity_w,
                cooling_capacity_w,
                rated_shr,
                fan_power_w,
                airflow_m3_s: None,
                fraction_heat_load_served,
                fraction_cool_load_served,
                setpoint,
                deadband_c: None,
                priority,
                latent_degradation_gamma: 0.0,
            },
        ));
    }
    parsed_heads.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.head_id.cmp(&b.1.head_id)));
    let ordered_heads: Vec<RawHead> = parsed_heads.into_iter().map(|(_, head)| head).collect();
    let ordered_zone_keys: Vec<ZoneKey> = ordered_heads
        .iter()
        .map(|head| head.zone_key.clone())
        .collect();
    let (composite_controller, composite_reconciled) =
        building_composite_control_metadata(building, &ordered_zone_keys)?;
    let head_ids: std::collections::BTreeSet<&str> = ordered_heads
        .iter()
        .map(|head| head.head_id.as_str())
        .collect();
    if let ModePriority::MasterZone { master_head_id } = &mode_priority
        && !head_ids.contains(master_head_id.as_str())
    {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': MasterHead idref '{master_head_id}' names no indoor head"
            )
            .into(),
        ));
    }
    for (index, head) in ordered_heads.iter().enumerate() {
        head.validate(index)?;
    }

    let cooling_axis =
        resolve_hpxml_outdoor_axis("cooling", system, defaults, &system_id, warnings)?;
    let heating_axis =
        resolve_hpxml_outdoor_axis("heating", system, defaults, &system_id, warnings)?;
    let mut params = Map::new();
    params.insert(
        "heads".to_string(),
        serde_json::to_value(&ordered_heads).map_err(|err| {
            HpxmlError::Parse(format!("heads serialization failed: {err}").into())
        })?,
    );
    params.insert(
        "cooling".to_string(),
        serde_json::to_value(&cooling_axis).map_err(|err| {
            HpxmlError::Parse(format!("cooling axis serialization failed: {err}").into())
        })?,
    );
    params.insert(
        "heating".to_string(),
        serde_json::to_value(&heating_axis).map_err(|err| {
            HpxmlError::Parse(format!("heating axis serialization failed: {err}").into())
        })?,
    );
    params.insert(
        "piping_correction_factor_cooling".to_string(),
        json!(piping_correction_factor_cooling),
    );
    params.insert(
        "piping_correction_factor_heating".to_string(),
        json!(piping_correction_factor_heating),
    );
    params.insert(
        "mode_priority".to_string(),
        serde_json::to_value(&mode_priority).map_err(|err| {
            HpxmlError::Parse(format!("mode_priority serialization failed: {err}").into())
        })?,
    );
    params.insert(
        "min_mode_switch_time_s".to_string(),
        json!(min_mode_switch_time_s),
    );
    params.insert(
        "capacity_allocation_policy".to_string(),
        serde_json::to_value(capacity_allocation_policy).map_err(|err| {
            HpxmlError::Parse(format!("allocation policy serialization failed: {err}").into())
        })?,
    );
    let defrost = {
        let mut config = super::resolve_hvac::air_source_defrost_config(
            building.defrost_model_type,
            &system_id,
        )?;
        // Composite VRF multi-head units keep the continuous default.
        config.defrost_discrete_cycle = false;
        config
    };
    params.insert(
        "defrost".to_string(),
        serde_json::to_value(defrost).map_err(|err| {
            HpxmlError::Parse(format!("defrost serialization failed: {err}").into())
        })?,
    );
    let mut crankcase_w = None;
    if let Some(v) =
        child_f64_in_system(extension, &CRANKCASE_HEATER_POWER_WATTS, Some(&system_id))?
    {
        validate_non_negative_hpxml_power(
            v,
            "HeatPump/extension/CrankcaseHeaterPowerWatts",
            "HeatPump",
            &system_id,
        )?;
        crankcase_w = Some(v);
    }
    if let Some(v) = child_f64(heat_pump, &CRANKCASE_HEATER_WATTS)? {
        validate_non_negative_hpxml_power(
            v,
            "HeatPump/CrankcaseHeaterWatts",
            "HeatPump",
            &system_id,
        )?;
        crankcase_w = Some(v);
    }
    params.insert(
        "crankcase_heater_w".to_string(),
        json!(
            crankcase_w
                .unwrap_or(hares_equipment::hvac::crankcase::DEFAULT_MSHP_CRANKCASE_HEATER_W)
        ),
    );
    params.insert(
        "crankcase_max_temp_c".to_string(),
        json!(hares_equipment::hvac::crankcase::MSHP_CRANKCASE_HEATER_THRESHOLD_C),
    );
    params.insert("pan_heater_w".to_string(), json!(pan_heater_w));
    params.insert("pan_heater_temp_c".to_string(), json!(pan_heater_temp_c));
    params.insert(
        "design_combination_ratio".to_string(),
        json!(hares_equipment::hvac::multi_head::config::DEFAULT_DESIGN_COMBINATION_RATIO),
    );
    params.insert("num_compressors".to_string(), json!(1));
    params.insert("heat_recovery".to_string(), json!(false));
    params.insert(
        "condenser_type".to_string(),
        serde_json::to_value(CondenserType::AirCooled).map_err(|err| {
            HpxmlError::Parse(format!("condenser_type serialization failed: {err}").into())
        })?,
    );
    params.insert("integrated_electric_backup".to_string(), json!(false));
    params.insert("continuous_fan".to_string(), json!(false));
    if let Some(controller) = composite_controller {
        params.insert("hvac_controller".to_string(), controller);
    }
    if let Some(reconciled) = composite_reconciled {
        params.insert("setpoints_reconciled".to_string(), reconciled);
    }
    insert_autosizing_params(&mut params, heat_pump, true, true, false)?;

    let (pending_heating, pending_cooling) = multi_head_pending_axes(&params)?;
    if pending_heating {
        params.insert("autosize_heating".to_string(), json!(true));
    }
    if pending_cooling {
        params.insert("autosize_cooling".to_string(), json!(true));
    }
    let typed_config = if pending_heating || pending_cooling {
        validate_raw_multi_head_config(&system_id, &params)?;
        None
    } else {
        Some(build_multi_head_typed_config(&system_id, &params)?)
    };

    let mut spec = super::equipment::build_spec(
        MULTI_HEAD_MINI_SPLIT_NAME.to_string(),
        FuelType::Electric,
        params,
        defaults,
    );
    spec.typed_config = typed_config;
    spec.system_id = element_id(heat_pump);
    spec.zone_key = None;
    spec.head_zone_keys = ordered_heads
        .iter()
        .map(|head| head.zone_key.clone())
        .collect();
    specs.push(spec);
    Ok(())
}

fn resolve_hpxml_outdoor_axis(
    axis_label: &str,
    system: &HvacSystem,
    defaults: &DefaultsStore,
    system_id: &str,
    warnings: &mut Vec<Warning>,
) -> Result<RawOutdoorAxis, HpxmlError> {
    let is_heating = axis_label == "heating";
    let equipment_name = if is_heating {
        "MSHP Heater"
    } else {
        "MSHP Cooler"
    };
    let capacity = if is_heating {
        system.heating_capacity_w
    } else {
        system.cooling_capacity_w
    };
    if let Some(capacity) = capacity
        && (!capacity.is_finite() || capacity <= 0.0)
    {
        return Err(HpxmlError::InvalidField {
            path: if is_heating {
                "HeatPump/HeatingCapacity"
            } else {
                "HeatPump/CoolingCapacity"
            },
            system_kind: "HeatPump",
            system_id: system_id.to_string(),
            value_received: capacity.to_string(),
            reason: "outdoor capacity must be finite and positive".into(),
        });
    }
    let mut temp = Map::new();
    let capacity_key = if is_heating {
        "heating_capacity_w"
    } else {
        "cooling_capacity_w"
    };
    insert_capacity_param(&mut temp, capacity, capacity_key);
    let channel = if is_heating {
        EfficiencyChannel::Heating
    } else {
        EfficiencyChannel::Cooling
    };
    insert_efficiency_params(&mut temp, system, channel, true, equipment_name, warnings)?;
    set_speed_fallback(&mut temp, 4);
    resolve_multispeed_outdoor_axis(
        axis_label, &mut temp, defaults, system_id, system_id, capacity, warnings,
    )
}

/// Flatten one raw outdoor axis declaration from a manifest into the parameter
/// bag JSON value.
pub(crate) fn raw_axis_value(
    rating: Option<HvacRating>,
    rated_capacity_w: Option<f64>,
    vrf_sys_curve: Option<VrfSysCurveAxisConfig>,
    multispeed_stages: Option<MultispeedOutdoorAxisConfig>,
) -> Result<Value, HpxmlError> {
    let choices = usize::from(rating.is_some())
        + usize::from(vrf_sys_curve.is_some())
        + usize::from(multispeed_stages.is_some());
    if choices != 1 {
        return Err(HpxmlError::Parse(
            "a multi-head outdoor axis declares exactly one of rating, vrf_sys_curve, or multispeed_stages"
                .into(),
        ));
    }
    if let Some(rating) = rating {
        return serde_json::to_value(RawOutdoorAxis::Rating(RawRatingAxis {
            rating,
            rated_capacity_w,
        }))
        .map_err(|err| HpxmlError::Parse(format!("axis serialization failed: {err}").into()));
    }
    if let Some(config) = vrf_sys_curve {
        if rated_capacity_w.is_some() {
            return Err(HpxmlError::Parse(
                "an explicit vrf_sys_curve axis carries its rated_capacity_w; remove the separate capacity declaration"
                    .into(),
            ));
        }
        return serde_json::to_value(RawOutdoorAxis::VrfSysCurve(config))
            .map_err(|err| HpxmlError::Parse(format!("axis serialization failed: {err}").into()));
    }
    let config = multispeed_stages.expect("checked above");
    if rated_capacity_w.is_some() {
        return Err(HpxmlError::Parse(
            "an explicit multispeed_stages axis carries its stage_capacities_w; remove the separate capacity declaration"
                .into(),
        ));
    }
    serde_json::to_value(RawOutdoorAxis::MultispeedStages(RawMultispeedAxis {
        stage_capacities_w: Some(config.stage_capacities_w),
        stage_capacity_ratios: None,
        stage_eirs: config.stage_eirs,
        speed_control_mode: config.speed_control_mode,
        plf_cd: config.plf_cd,
        min_plr: config.min_plr,
        curves: config.curves,
    }))
    .map_err(|err| HpxmlError::Parse(format!("axis serialization failed: {err}").into()))
}

/// Build one raw head declaration from a manifest head entry.
pub(crate) fn raw_head_value(head: &RawHead) -> Result<Value, HpxmlError> {
    serde_json::to_value(head)
        .map_err(|err| HpxmlError::Parse(format!("head serialization failed: {err}").into()))
}

/// Validate a raw head declaration for manifest validation.
pub(crate) fn validate_manifest_head(head: &RawHead, index: usize) -> Result<(), HpxmlError> {
    head.validate(index)
}

/// Whether a raw axis carries a supported rating declaration.
pub(crate) fn validate_manifest_axis(axis: &RawOutdoorAxis, label: &str) -> Result<(), HpxmlError> {
    axis.validate(label)
}
