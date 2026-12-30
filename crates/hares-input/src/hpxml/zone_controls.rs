//! Zone and HVAC-control binding policy: served-zone resolution, per-zone
//! `HVACControl` profiles, primary-system designations, and aggregate load
//! fraction validation.

use hares_equipment::hvac::ThermalSetpoints;
use hares_equipment::{ConfigPayload, SetpointReconciliation};
use hares_types::{Conditioning, ScheduleSourceConfig, SpaceKind, ZoneKey};
use serde_json::{Map, Value, json};

use super::HpxmlError;
use super::building::{Building, XmlNode};
use super::elements::*;
use super::equipment::EquipmentSpec;
use super::hvac_sequence::validate_aggregate_load_fraction;
use super::validation::ValidationError;
use super::xml_helpers::element_id;
use crate::schedule_resolve::validate_setpoint_profile;

/// The zone an equipment node names through `<AttachedToZone idref="...">`,
/// or the legacy unique conditioned indoor zone when the building has exactly
/// one. Multiple conditioned zones with no binding return `(None, None)` so a
/// manifest `hvac_bindings` row can bind the equipment before assembly; an
/// unbound unit is rejected fail-closed at assembly.
pub(super) fn resolve_equipment_zone(
    building: &Building,
    node: &XmlNode,
    equipment: &str,
    require_conditioned: bool,
) -> std::result::Result<(Option<u16>, Option<ZoneKey>), HpxmlError> {
    if let Some(attached) = node.child(&ATTACHED_TO_ZONE) {
        let idref = attached
            .attrs
            .get("idref")
            .map(String::as_str)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{equipment}': AttachedToZone has no idref, so its zone cannot be resolved"
                    )
                    .into(),
                )
            })?;
        let key = ZoneKey::from(idref);
        let index = building
            .zone_index_by_key(&key)
            .or_else(|| {
                // A native one-zone `<Zones>` declaration normalizes to the
                // legacy key when the building is parsed, before equipment
                // resolution. Accept only the original id actually declared in
                // this document; any other dangling idref remains an error.
                if building.is_multi_zone()
                    || !building
                        .details_xml
                        .child(&ZONES)
                        .is_some_and(|zones| {
                            zones
                                .children_named(&ZONE)
                                .any(|zone| element_id(zone).as_deref() == Some(idref))
                        })
                {
                    return None;
                }
                building.conditioned_zone_index().ok().flatten()
            })
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{equipment}': AttachedToZone idref '{idref}' matches no declared zone"
                    )
                    .into(),
                )
            })?;
        let zone = &building.zones[index];
        if zone.kind != SpaceKind::Indoor
            || (require_conditioned && zone.conditioning != Conditioning::Conditioned)
        {
            return Err(HpxmlError::InvalidField {
                path: "AttachedToZone",
                system_kind: "Equipment",
                system_id: equipment.to_string(),
                value_received: idref.to_string(),
                reason: if require_conditioned {
                    "the attached zone must be a conditioned indoor zone".into()
                } else {
                    "the attached zone must be an indoor zone".into()
                },
            });
        }
        return Ok((
            Some(u16::try_from(index + 1).unwrap_or(u16::MAX)),
            Some(zone.key.clone()),
        ));
    }
    match building.conditioned_zone_index() {
        Ok(Some(index)) => {
            let key = building.zones[index].key.clone();
            Ok((
                Some(u16::try_from(index + 1).unwrap_or(u16::MAX)),
                Some(key),
            ))
        }
        Ok(None) if !require_conditioned => Ok((None, None)),
        Ok(None) => Err(HpxmlError::NoConditionedZone {
            equipment: equipment.to_string(),
        }),
        Err(err) => {
            if building.has_zone_manifest {
                // A manifest may bind this equipment to one zone before
                // assembly; an unbound unit fails closed there.
                Ok((None, None))
            } else {
                Err(HpxmlError::Parse(
                    format!(
                        "equipment '{equipment}': {err}; bind the equipment to its served zone explicitly with <AttachedToZone>"
                    )
                    .into(),
                ))
            }
        }
    }
}

/// Id (1-indexed) of the building's one conditioned zone, for `equipment`
/// that conditions it (HVAC here, the dehumidifier in `resolve_loads`). A
/// building with none cannot host the equipment: a typed error naming it.
pub(super) fn conditioned_zone_id(
    building: &Building,
    equipment: &str,
) -> std::result::Result<u16, HpxmlError> {
    let idx = building
        .conditioned_zone_index()?
        .ok_or_else(|| HpxmlError::NoConditionedZone {
            equipment: equipment.to_string(),
        })?;
    Ok((idx as u16) + 1)
}

/// Read one axis's primary designation, rejecting repeated declarations rather
/// than silently giving the first declaration precedence.
pub(super) fn primary_designation_idref(
    hvac: &XmlNode,
    element: &'static HpxmlElement,
) -> std::result::Result<Option<String>, HpxmlError> {
    let Some(plant) = hvac.child(&HVAC_PLANT) else {
        return Ok(None);
    };
    let mut designations = plant
        .children_named(&PRIMARY_SYSTEMS)
        .flat_map(|primary_systems| primary_systems.children_named(element));
    let idref = designations
        .next()
        .and_then(|node| node.attrs.get("idref").cloned());
    if designations.next().is_some() {
        return Err(HpxmlError::SchemaValidation(ValidationError::new(
            element.name,
            format!(
                "multiple {} designations found; exactly one system must be designated as primary",
                element.name
            ),
        )));
    }
    Ok(idref)
}

/// Check that the primary designation for heating/cooling is valid.
///
/// When more than one system provides heating (or cooling), HPXML requires
/// exactly one `<PrimaryHeatingSystem>` (or `<PrimaryCoolingSystem>`) to
/// designate which system is primary. This function validates the designation
/// and marks the matching `EquipmentSpec` with `primary_role`.
///
/// Returns a typed error when:
/// - Zero primary designations found but multiple systems are present
/// - The designated `idref` does not match exactly one parsed `SystemIdentifier/@id`
pub(super) fn check_primary_designation_invariant(
    mode: &str,
    parsed_ids: &[String],
    primary_idref: Option<&str>,
    specs: &mut [EquipmentSpec],
    start_idx: usize,
) -> std::result::Result<(), HpxmlError> {
    let count = parsed_ids.len();
    let system_label = if mode == "heating" {
        "Heating"
    } else {
        "Cooling"
    };

    // One system needs no primary designation. When a designation is present,
    // however, it must still name that one system on this axis: the exemption
    // is from requiring the element, not from validating a supplied idref.
    if count <= 1 && primary_idref.is_none() {
        return Ok(());
    }

    let Some(idref) = primary_idref else {
        return Err(HpxmlError::SchemaValidation(ValidationError::new(
            format!("Primary{system_label}System"),
            format!(
                "HPXML has {count} systems providing {mode} but no \
                 Primary{system_label}System designation; exactly one system \
                 must be designated as primary"
            ),
        )));
    };

    let match_count = parsed_ids
        .iter()
        .filter(|parsed_id| parsed_id.as_str() == idref)
        .count();
    // The designation must name exactly one system on this axis: zero matches
    // (an idref pointing at the other axis's system) fails closed here rather
    // than matching that system's spec across the shared slice and accepting
    // the document with no primary marked.
    if match_count != 1 {
        let detail = if match_count == 0 {
            "no system matches that ID".to_string()
        } else {
            format!("{match_count} {mode} systems share that ID")
        };
        return Err(HpxmlError::SchemaValidation(ValidationError::new(
            format!("Primary{system_label}System"),
            format!(
                "designated '{idref}' but {detail}; exactly one system must match the \
                 primary designation (parsed: {parsed_ids:?})"
            ),
        )));
    }

    let primary_roles: Vec<(usize, &mut EquipmentSpec)> = specs[start_idx..]
        .iter_mut()
        .enumerate()
        .filter(|(_, s)| s.system_id.as_deref().is_some_and(|id| id == idref))
        .collect();

    if primary_roles.is_empty() {
        return Err(HpxmlError::SchemaValidation(ValidationError::new(
            format!("Primary{system_label}System"),
            format!(
                "designated '{idref}' but no parsed system matches that ID \
                 (parsed: {parsed_ids:?})"
            ),
        )));
    }

    for (_, spec) in primary_roles {
        // Only mark heating-type specs for heating primary and cooling-type specs
        // for cooling primary. Heat pump elements create both a heater and a cooler
        // spec sharing the same system_id, so when PrimaryHeatingSystem and
        // PrimaryCoolingSystem both point to the same HeatPump id, the heater gets
        // "heating" and the cooler gets "cooling": no cross-contamination.
        let is_cooling_eq = spec.name.ends_with(" Cooler")
            || matches!(spec.name.as_str(), "Air Conditioner" | "Room AC");
        let is_heating_eq = spec.name.ends_with(" Heater")
            || matches!(
                spec.name.as_str(),
                "Gas Furnace"
                    | "Electric Furnace"
                    | "Gas Boiler"
                    | "Electric Boiler"
                    | "Electric Baseboard"
                    | "Ideal HVAC"
            );

        match mode {
            "heating" if is_heating_eq => {
                spec.primary_role = Some("heating".to_string());
            }
            "cooling" if is_cooling_eq => {
                spec.primary_role = Some("cooling".to_string());
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn setpoint_source_value(source: ScheduleSourceConfig) -> Value {
    serde_json::to_value(source).expect("ScheduleSourceConfig serialization must succeed")
}

pub(super) fn daily_profile_source(weekday: [f64; 24], weekend: [f64; 24]) -> Value {
    setpoint_source_value(ScheduleSourceConfig::DailyProfile {
        weekday,
        weekend,
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    })
}

/// Parse HVACControl setpoints and return them as JSON key-value pairs
/// ready for injection into HVAC equipment config.
///
/// Delegates to the shared `xml_helpers::parse_setpoint_from_control` for
/// the actual XML parsing logic.
pub(super) fn parse_hvac_setpoint_params(
    details: &XmlNode,
) -> std::result::Result<Vec<(String, Value)>, HpxmlError> {
    let Some(control) = super::xml_helpers::find_hvac_control(details) else {
        return Ok(Vec::new());
    };
    parse_hvac_setpoint_params_from_control(control)
}

/// Whether the overlay manifest supplies both heating and cooling setpoints
/// for every conditioned indoor zone, so skipping an unbound HPXML control
/// cannot silently replace any zone's profile with the default thermostat.
fn manifest_replaces_zone_controls(building: &Building) -> bool {
    let mut conditioned = 0usize;
    for zone in &building.zones {
        if zone.kind != SpaceKind::Indoor || zone.conditioning != Conditioning::Conditioned {
            continue;
        }
        conditioned += 1;
        if zone.heating_setpoint_c.is_none() || zone.cooling_setpoint_c.is_none() {
            return false;
        }
    }
    conditioned > 0
}

/// Per-zone `HVACControl` profiles when the building needs explicit control
/// binding.
pub(super) type ZoneHvacControlProfiles = std::collections::HashMap<ZoneKey, Vec<(String, Value)>>;

/// Which control regime a building's HPXML `<HVACControl>` set selects.
#[derive(Debug)]
pub(super) enum ZoneHvacControls {
    /// No `<HVACControl>` elements, or a single unbound control on a
    /// single-zone building: callers read the legacy global control path.
    LegacyGlobal,
    /// Every HPXML `<HVACControl>` was unbound and skipped because the zone
    /// manifest replaces per-zone controls; callers neither broadcast the
    /// skipped control nor fail closed for missing per-zone profiles.
    ManifestReplacedEmpty,
    /// Non-empty map of `<HVACControl>` elements bound via
    /// `<AttachedToZone idref=...>`.
    ExplicitPerZone(ZoneHvacControlProfiles),
}

pub(super) fn collect_zone_hvac_controls(
    building: &Building,
    details: &XmlNode,
) -> std::result::Result<ZoneHvacControls, HpxmlError> {
    let controls = super::xml_helpers::all_hvac_controls(details);
    if controls.is_empty()
        || (!building.is_multi_zone()
            && controls.len() == 1
            && controls[0].child(&ATTACHED_TO_ZONE).is_none()
            && !(building.has_zone_manifest && manifest_replaces_zone_controls(building)))
    {
        return Ok(ZoneHvacControls::LegacyGlobal);
    }
    let mut profiles = std::collections::HashMap::new();
    for control in controls {
        let Some(attached) = control.child(&ATTACHED_TO_ZONE) else {
            if building.has_zone_manifest && manifest_replaces_zone_controls(building) {
                // The sidecar manifest replaces the per-zone setpoint profiles
                // for every conditioned indoor zone; an unbound HPXML control
                // is not broadcast across zones.
                continue;
            }
            return Err(HpxmlError::MissingField {
                path: "HVACControl/AttachedToZone",
                system_kind: "HVACControl",
                system_id: element_id(control).unwrap_or_else(|| "control".to_string()),
                reason: if building.has_zone_manifest {
                    "a multi-zone building with a ZoneManifest must either bind each custom HVACControl to its zone with <AttachedToZone idref=...> or have the manifest supply heating and cooling setpoints for every conditioned indoor zone; an unbound control is never broadcast"
                } else {
                    "a multi-zone building must bind each custom HVACControl to its zone with <AttachedToZone idref=...>; an unbound control is never broadcast"
                },
            });
        };
        let idref = attached
            .attrs
            .get("idref")
            .map(String::as_str)
            .ok_or_else(|| HpxmlError::Parse("HVACControl/AttachedToZone has no idref".into()))?;
        let key = ZoneKey::from(idref);
        let key = if building.zone_by_key(&key).is_some() {
            key
        } else {
            let native_one_zone_match = !building.is_multi_zone()
                && building.details_xml.child(&ZONES).is_some_and(|zones| {
                    zones
                        .children_named(&ZONE)
                        .any(|zone| element_id(zone).as_deref() == Some(idref))
                });
            if native_one_zone_match && let Ok(Some(index)) = building.conditioned_zone_index() {
                building.zones[index].key.clone()
            } else {
                return Err(HpxmlError::Parse(
                    format!("HVACControl AttachedToZone idref '{idref}' matches no declared zone")
                        .into(),
                ));
            }
        };
        let zone = building.zone_by_key(&key).ok_or_else(|| {
            HpxmlError::Parse(
                format!("HVACControl AttachedToZone idref '{idref}' matches no declared zone")
                    .into(),
            )
        })?;
        if zone.kind != SpaceKind::Indoor || zone.conditioning != Conditioning::Conditioned {
            return Err(HpxmlError::Parse(
                format!(
                    "HVACControl AttachedToZone idref '{idref}' names an unconditioned zone; controls bind to a conditioned indoor zone"
                )
                .into(),
            ));
        }
        if profiles.contains_key(&key) {
            return Err(HpxmlError::Parse(
                format!("more than one HVACControl is bound to zone '{idref}'").into(),
            ));
        }
        let mut params = parse_hvac_setpoint_params_from_control(control)?;
        params.push((
            "hvac_controller".to_string(),
            json!(super::xml_helpers::parse_connected_device_from_control(
                control
            )?),
        ));
        profiles.insert(key, params);
    }
    if profiles.is_empty() {
        return Ok(ZoneHvacControls::ManifestReplacedEmpty);
    }
    Ok(ZoneHvacControls::ExplicitPerZone(profiles))
}

pub(super) fn parse_hvac_setpoint_params_from_control(
    control: &XmlNode,
) -> std::result::Result<Vec<(String, Value)>, HpxmlError> {
    let mut out = Vec::new();
    let mut heating: Option<([f64; 24], [f64; 24])> = None;
    let mut cooling: Option<([f64; 24], [f64; 24])> = None;
    for (hvac_type, slot) in [("Heating", &mut heating), ("Cooling", &mut cooling)] {
        let weekday = super::xml_helpers::parse_setpoint_from_control(control, hvac_type, true)?;
        let weekend = super::xml_helpers::parse_setpoint_from_control(control, hvac_type, false)?;
        if let Some(wd) = weekday {
            let mut weekday_arr = [0.0; 24];
            weekday_arr.copy_from_slice(&wd[..24]);
            let weekend_vec = weekend.unwrap_or_else(|| wd.clone());
            let mut weekend_arr = [0.0; 24];
            weekend_arr.copy_from_slice(&weekend_vec[..24]);
            *slot = Some((weekday_arr, weekend_arr));
        }
    }

    // Validate the declared values before reconciliation: an invalid pair
    // must not become acceptable merely because its midpoint is in band.
    // Every system kind (the Ideal HVAC included) takes these params, so an
    // out-of-band profile fails here, naming the side, the HVACControl
    // elements and the value, instead of reaching a thermostat that no name
    // list happens to cover.
    if let Some((wd, we)) = heating.as_ref() {
        validate_setpoint_profile("heating", &wd[..])?;
        validate_setpoint_profile("heating", &we[..])?;
    }
    if let Some((wd, we)) = cooling.as_ref() {
        validate_setpoint_profile("cooling", &wd[..])?;
        validate_setpoint_profile("cooling", &we[..])?;
    }

    if let (Some((h_wd, h_we)), Some((c_wd, c_we))) = (heating.as_mut(), cooling.as_mut()) {
        let mut reconciliations = Vec::<SetpointReconciliation>::new();
        if let Some(r) = reconcile_setpoint_pair(h_wd, c_wd, "weekday") {
            reconciliations.push(r);
        }
        if let Some(r) = reconcile_setpoint_pair(h_we, c_we, "weekend") {
            reconciliations.push(r);
        }
        if !reconciliations.is_empty() {
            let v = serde_json::to_value(&reconciliations)
                .expect("SetpointReconciliation must serialize");
            out.push(("setpoints_reconciled".to_string(), v));
        }
    }

    if let Some((wd, we)) = heating {
        out.push((
            "heating_setpoint_source".to_string(),
            daily_profile_source(wd, we),
        ));
    }
    if let Some((wd, we)) = cooling {
        out.push((
            "cooling_setpoint_source".to_string(),
            daily_profile_source(wd, we),
        ));
    }

    Ok(out)
}

/// Reconcile strictly inverted heating/cooling setpoint pairs to their
/// midpoint, matching OpenStudio-HPXML's rule (`hvac.rb`): a pair is
/// inverted when `cooling < heating` for the hour, and only then do both
/// axes move to `0.5 * (heating + cooling)`. Equal and non-inverted pairs
/// pass through verbatim, so a valid narrow pair (such as 75 F / 78 F) is
/// never widened, and the consuming thermostat's own deadband handles any
/// remaining overlap.
pub(super) fn reconcile_setpoint_pair(
    heating: &mut [f64; 24],
    cooling: &mut [f64; 24],
    day_label: &str,
) -> Option<SetpointReconciliation> {
    let original_heating = *heating;
    let original_cooling = *cooling;

    let mut inverted_hours = 0_u32;
    let mut worst_inversion_c = 0.0_f64;
    for h in 0..24 {
        let pair = ThermalSetpoints {
            heating_c: heating[h],
            cooling_c: cooling[h],
        };
        if let Some(midpoint) = pair.reconcile_inverted_to_midpoint() {
            inverted_hours += 1;
            worst_inversion_c = worst_inversion_c.max(heating[h] - cooling[h]);
            heating[h] = midpoint.heating_c;
            cooling[h] = midpoint.cooling_c;
        }
    }
    if inverted_hours > 0 {
        tracing::warn!(
            day = day_label,
            inverted_hours,
            worst_inversion_c,
            "heating/cooling setpoints inverted (cooling below heating); \
             reconciled to the OpenStudio-HPXML midpoint"
        );
        Some(SetpointReconciliation {
            day: day_label.to_string(),
            original_heating_c: original_heating,
            original_cooling_c: original_cooling,
            adjusted_heating_c: *heating,
            adjusted_cooling_c: *cooling,
        })
    } else {
        None
    }
}

pub(super) fn apply_building_setpoint_profiles(
    building: &Building,
    params: &mut Map<String, Value>,
    include_heating: bool,
    include_cooling: bool,
) -> std::result::Result<(), HpxmlError> {
    let mut heating = building.heating_weekday_setpoints_c.as_ref().map(|wd| {
        let mut weekday = [0.0; 24];
        weekday.copy_from_slice(&wd[..24]);
        let weekend = building
            .heating_weekend_setpoints_c
            .as_ref()
            .map(|vals| {
                let mut arr = [0.0; 24];
                arr.copy_from_slice(&vals[..24]);
                arr
            })
            .unwrap_or(weekday);
        (weekday, weekend)
    });
    let mut cooling = building.cooling_weekday_setpoints_c.as_ref().map(|wd| {
        let mut weekday = [0.0; 24];
        weekday.copy_from_slice(&wd[..24]);
        let weekend = building
            .cooling_weekend_setpoints_c
            .as_ref()
            .map(|vals| {
                let mut arr = [0.0; 24];
                arr.copy_from_slice(&vals[..24]);
                arr
            })
            .unwrap_or(weekday);
        (weekday, weekend)
    });

    // Each included side validates its declared values before
    // reconciliation, so an invalid pair cannot midpoint itself into the
    // plausible band. This is the distribution point every
    // setpoint-consuming spec takes (the Ideal HVAC included, whose heating
    // and cooling sources both ride it), so an out-of-band profile fails
    // the construction naming the side, the HVACControl elements and the
    // value, whatever spec the next new system type resolves into.
    if include_heating && let Some((weekday, weekend)) = heating.as_ref() {
        validate_setpoint_profile("heating", weekday)?;
        validate_setpoint_profile("heating", weekend)?;
    }
    if include_cooling && let Some((weekday, weekend)) = cooling.as_ref() {
        validate_setpoint_profile("cooling", weekday)?;
        validate_setpoint_profile("cooling", weekend)?;
    }

    if let (Some((h_wd, h_we)), Some((c_wd, c_we))) = (heating.as_mut(), cooling.as_mut()) {
        let mut reconciliations = Vec::<SetpointReconciliation>::new();
        if let Some(r) = reconcile_setpoint_pair(h_wd, c_wd, "weekday") {
            reconciliations.push(r);
        }
        if let Some(r) = reconcile_setpoint_pair(h_we, c_we, "weekend") {
            reconciliations.push(r);
        }
        if !reconciliations.is_empty() {
            let v = serde_json::to_value(&reconciliations)
                .expect("SetpointReconciliation must serialize");
            params.insert("setpoints_reconciled".to_string(), v);
        }
    }

    if include_heating && let Some((weekday, weekend)) = heating {
        params.insert(
            "heating_setpoint_source".to_string(),
            daily_profile_source(weekday, weekend),
        );
    }
    if include_cooling && let Some((weekday, weekend)) = cooling {
        params.insert(
            "cooling_setpoint_source".to_string(),
            daily_profile_source(weekday, weekend),
        );
    }
    Ok(())
}

/// Apply the HPXML control attached to a manifest-bound HVAC unit's zone.
/// Equipment whose zone was deferred during resolution otherwise misses the
/// profile selected by `AttachedToZone`; a rebind also clears a stale profile
/// when the new zone has no control. Manifest setpoints are applied afterward.
pub fn apply_zone_hvac_control_profile(
    building: &Building,
    spec: &mut EquipmentSpec,
) -> std::result::Result<(), HpxmlError> {
    if super::multi_head::is_multi_head_mini_split(&spec.name) {
        return apply_multi_head_zone_hvac_control_profile(building, spec);
    }
    if !is_heating_equipment(&spec.name) && !is_cooling_equipment(&spec.name) {
        return Ok(());
    }
    let ZoneHvacControls::ExplicitPerZone(profiles) =
        collect_zone_hvac_controls(building, &building.details_xml)?
    else {
        return Ok(());
    };
    let Some(zone_key) = spec.zone_key.as_ref() else {
        return Ok(());
    };
    let profile = profiles.get(zone_key).map_or(&[][..], Vec::as_slice);
    let value = |key: &str| {
        profile
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value)
    };
    for key in [
        "heating_setpoint_source",
        "cooling_setpoint_source",
        "setpoints_reconciled",
        "hvac_controller",
    ] {
        if let Some(value) = value(key) {
            spec.parameters.insert(key.to_string(), value.clone());
        } else {
            spec.parameters.remove(key);
        }
    }
    spec.heating_setpoint_source = None;
    spec.cooling_setpoint_source = None;

    let equipment_name = spec.effective_instance_name().to_string();
    if let Some(config) = spec.typed_config.as_mut() {
        config.setpoints_reconciled = value("setpoints_reconciled")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{}': invalid zone-control reconciliation data: {err}",
                        equipment_name
                    )
                    .into(),
                )
            })?;
        config.hvac_controller = value("hvac_controller")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{}': invalid zone-controller metadata: {err}",
                        equipment_name
                    )
                    .into(),
                )
            })?
            .unwrap_or_default();
        let ConfigPayload::Typed {
            type_name, data, ..
        } = &mut config.payload
        else {
            return Ok(());
        };
        let Some(object) = data.as_object_mut() else {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{}': its typed payload is not an object",
                    equipment_name
                )
                .into(),
            ));
        };
        let setpoint = object
            .entry("setpoint".to_string())
            .or_insert_with(|| json!({}));
        let Some(setpoint) = setpoint.as_object_mut() else {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{}': its typed setpoint payload is not an object",
                    equipment_name
                )
                .into(),
            ));
        };
        for key in ["heating_setpoint_source", "cooling_setpoint_source"] {
            setpoint.insert(
                key.to_string(),
                value(key).cloned().unwrap_or(serde_json::Value::Null),
            );
        }
        hares_equipment::validate_typed_payload(type_name, data).map_err(|err| {
            HpxmlError::Parse(
                format!(
                    "equipment '{}': its zone control was rejected by the typed config: {err}",
                    equipment_name
                )
                .into(),
            )
        })?;
    }
    Ok(())
}

fn apply_multi_head_zone_hvac_control_profile(
    building: &Building,
    spec: &mut EquipmentSpec,
) -> std::result::Result<(), HpxmlError> {
    let ZoneHvacControls::ExplicitPerZone(profiles) =
        collect_zone_hvac_controls(building, &building.details_xml)?
    else {
        return Ok(());
    };
    let equipment_name = spec.effective_instance_name().to_string();
    let zone_keys = spec.head_zone_keys.clone();
    if zone_keys.is_empty() {
        return Ok(());
    }
    let mut profile_setpoints = Vec::with_capacity(zone_keys.len());
    for key in &zone_keys {
        let profile = profiles.get(key).ok_or_else(|| {
            HpxmlError::SchemaValidation(ValidationError::new(
                "MultiHeadMiniSplit",
                format!(
                    "head zone '{key}' has no explicit HVACControl profile; a multi-zone control set must bind every head zone"
                ),
            ))
        })?;
        let setpoint = super::multi_head::head_setpoint_from_profile(profile)?;
        profile_setpoints.push((setpoint, profile.clone()));
    }
    let apply_to_heads = |heads_value: &mut Value,
                          label: &str|
     -> std::result::Result<(), HpxmlError> {
        let Some(array) = heads_value.as_array_mut() else {
            return Err(HpxmlError::Parse(
                format!("equipment '{equipment_name}': {label} heads payload is not an array")
                    .into(),
            ));
        };
        if array.len() != zone_keys.len() {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{equipment_name}': {label} heads payload has {} entries but head_zone_keys has {}",
                    array.len(),
                    zone_keys.len()
                )
                .into(),
            ));
        }
        for (index, (setpoint, _)) in profile_setpoints.iter().enumerate() {
            let head = array[index].as_object_mut().ok_or_else(|| {
                HpxmlError::Parse(
                    format!("equipment '{equipment_name}': {label} head {index} is not an object")
                        .into(),
                )
            })?;
            if head.get("zone_key").and_then(Value::as_str) != Some(zone_keys[index].as_str()) {
                return Err(HpxmlError::Parse(
                    format!(
                        "equipment '{equipment_name}': {label} head {index} zone does not match head_zone_keys[{}]",
                        index
                    )
                    .into(),
                ));
            }
            let mut merged = head
                .get("setpoint")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let new_setpoint = serde_json::to_value(setpoint).map_err(|err| {
                HpxmlError::Parse(
                    format!("equipment '{equipment_name}': setpoint serialization failed: {err}")
                        .into(),
                )
            })?;
            for key in [
                "heating_setpoint_c",
                "heating_setpoint_source",
                "cooling_setpoint_c",
                "cooling_setpoint_source",
            ] {
                if let Some(value) = new_setpoint.get(key) {
                    merged.insert(key.to_string(), value.clone());
                } else {
                    merged.remove(key);
                }
            }
            head.insert("setpoint".to_string(), Value::Object(merged));
        }
        Ok(())
    };
    let heads_from_params = spec.parameters.get_mut("heads").ok_or_else(|| {
        HpxmlError::Parse(
            format!(
                "equipment '{equipment_name}': Multi Head Mini Split parameters carry no heads"
            )
            .into(),
        )
    })?;
    apply_to_heads(heads_from_params, "parameter")?;
    if let Some(config) = spec.typed_config.as_mut() {
        let ConfigPayload::Typed {
            type_name, data, ..
        } = &mut config.payload
        else {
            return Ok(());
        };
        let Some(object) = data.as_object_mut() else {
            return Err(HpxmlError::Parse(
                format!("equipment '{equipment_name}': its typed payload is not an object").into(),
            ));
        };
        let heads = object.get_mut("heads").ok_or_else(|| {
            HpxmlError::Parse(
                format!("equipment '{equipment_name}': its typed payload carries no heads").into(),
            )
        })?;
        apply_to_heads(heads, "typed")?;
        hares_equipment::validate_typed_payload(type_name, data).map_err(|err| {
            HpxmlError::Parse(
                format!(
                    "equipment '{equipment_name}': its zone control was rejected by the typed config: {err}"
                )
                .into(),
            )
        })?;
    }
    for key in [
        "heating_setpoint_source",
        "cooling_setpoint_source",
        "setpoints_reconciled",
        "hvac_controller",
    ] {
        spec.parameters.remove(key);
    }
    spec.heating_setpoint_source = None;
    spec.cooling_setpoint_source = None;
    if let Some((_, first_profile)) = profile_setpoints.first() {
        let first_map: Map<String, Value> = first_profile.iter().cloned().collect();
        if let Some(value) = first_map.get("hvac_controller") {
            serde_json::from_value::<hares_types::HvacControllerMetadata>(value.clone()).map_err(
                |err| {
                    HpxmlError::Parse(
                        format!(
                            "equipment '{equipment_name}': invalid zone-controller metadata: {err}"
                        )
                        .into(),
                    )
                },
            )?;
            spec.parameters
                .insert("hvac_controller".to_string(), value.clone());
        }
        if let Some(value) = first_map.get("setpoints_reconciled") {
            serde_json::from_value::<Vec<hares_equipment::SetpointReconciliation>>(value.clone())
                .map_err(|err| {
                    HpxmlError::Parse(
                        format!(
                            "equipment '{equipment_name}': invalid zone-control reconciliation data: {err}"
                        )
                        .into(),
                    )
                })?;
            spec.parameters
                .insert("setpoints_reconciled".to_string(), value.clone());
        }
        if let Some(config) = spec.typed_config.as_mut() {
            config.hvac_controller = first_map
                .get("hvac_controller")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .map_err(|err| {
                    HpxmlError::Parse(
                        format!(
                            "equipment '{equipment_name}': invalid zone-controller metadata: {err}"
                        )
                        .into(),
                    )
                })?
                .unwrap_or_default();
            config.setpoints_reconciled = first_map
                .get("setpoints_reconciled")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .map_err(|err| {
                    HpxmlError::Parse(
                        format!(
                            "equipment '{equipment_name}': invalid zone-control reconciliation data: {err}"
                        )
                        .into(),
                    )
                })?;
        }
    }
    Ok(())
}

/// Whether `name` is an HVAC system whose setpoints the thermostat controls.
/// Dehumidifiers, water heaters, ventilation fans, and loads are excluded so a
/// manifest zone setpoint cannot attach heating/cooling setpoint metadata to
/// equipment that does not consume one.
#[must_use]
pub fn is_hvac_setpoint_equipment(name: &str) -> bool {
    is_heating_equipment(name) || is_cooling_equipment(name)
}

fn is_heating_equipment(name: &str) -> bool {
    matches!(
        name,
        "Gas Furnace"
            | "Electric Furnace"
            | "Gas Boiler"
            | "Electric Boiler"
            | "Electric Baseboard"
            | "Ideal HVAC"
            | "ASHP Heater"
            | "MSHP Heater"
            | "GSHP Heater"
            | "WSHP Heater"
    )
}

fn is_cooling_equipment(name: &str) -> bool {
    matches!(
        name,
        "Air Conditioner"
            | "Room AC"
            | "Ideal HVAC"
            | "ASHP Cooler"
            | "MSHP Cooler"
            | "GSHP Cooler"
            | "WSHP Cooler"
    )
}

/// Re-run the per-zone HVAC aggregate load-fraction and primary-system
/// invariants after a `ZoneManifest` has assigned served zones to systems the
/// HPXML resolver deferred. Delivery-share values are read unchanged from the
/// generated parameters; a heat pump's separate backup heating system stays
/// excluded from the heating aggregate.
///
/// # Errors
///
/// A schema validation error naming the zone, axis, participating system IDs,
/// or the missing/duplicate primary designation.
pub fn validate_zone_hvac_bindings(
    building: &Building,
    specs: &mut [EquipmentSpec],
) -> std::result::Result<(), HpxmlError> {
    validate_multi_head_hvac_bindings(building, specs)?;
    fn axis_value(spec: &EquipmentSpec, key: &str) -> Option<f64> {
        spec.parameters
            .get(key)
            .and_then(Value::as_f64)
            .or_else(
                || match spec.typed_config.as_ref().map(|config| &config.payload) {
                    Some(ConfigPayload::Typed { data, .. }) => {
                        data.get(key).and_then(Value::as_f64)
                    }
                    _ => None,
                },
            )
    }

    fn axis_fraction(spec: &EquipmentSpec, axis: &str) -> f64 {
        let axis_key = match axis {
            "heating" => "fraction_heating_load_served",
            _ => "fraction_cooling_load_served",
        };
        axis_value(spec, axis_key)
            .or_else(|| axis_value(spec, "fraction_load_served"))
            .unwrap_or(1.0)
    }

    fn numeric_spec_zone(spec: &EquipmentSpec) -> std::result::Result<Option<u16>, HpxmlError> {
        let raw = match spec.parameters.get("zone_id") {
            None => None,
            Some(value) => {
                let id = value.as_f64().filter(|id| {
                    id.is_finite() && *id >= 1.0 && id.fract() == 0.0 && *id <= f64::from(u16::MAX)
                });
                let Some(id) = id else {
                    return Err(HpxmlError::Parse(
                        format!(
                            "equipment '{}' has malformed zone_id {value}",
                            spec.effective_instance_name()
                        )
                        .into(),
                    ));
                };
                Some(id as u16)
            }
        };
        let typed = spec
            .typed_config
            .as_ref()
            .map(hares_equipment::EquipmentConfig::zone_id)
            .transpose()
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{}' zone_id could not be read: {err}",
                        spec.effective_instance_name()
                    )
                    .into(),
                )
            })?
            .flatten()
            .map(|zone| zone.0);
        if let (Some(raw), Some(typed)) = (raw, typed)
            && raw != typed
        {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{}' has conflicting zone bindings: raw zone_id is {raw} but the typed config names {typed}",
                    spec.effective_instance_name()
                )
                .into(),
            ));
        }
        Ok(raw.or(typed))
    }

    for (axis, field, is_axis) in [
        (
            "heating",
            "FractionHeatLoadServed",
            is_heating_equipment as fn(&str) -> bool,
        ),
        (
            "cooling",
            "FractionCoolLoadServed",
            is_cooling_equipment as fn(&str) -> bool,
        ),
    ] {
        let mut groups: std::collections::BTreeMap<ZoneKey, (u16, Vec<usize>)> =
            std::collections::BTreeMap::new();
        for (idx, spec) in specs.iter().enumerate() {
            if !is_axis(&spec.name) {
                continue;
            }
            if axis == "heating" && spec.hvac_is_backup {
                continue;
            }
            let zone_index = if let Some(zone_key) = spec.zone_key.as_ref() {
                building.zone_index_by_key(zone_key).ok_or_else(|| {
                    HpxmlError::Parse(
                        format!(
                            "zone-bound HVAC validation: equipment '{}' references unknown zone '{}'",
                            spec.effective_instance_name(),
                            zone_key
                        )
                        .into(),
                    )
                })?
            } else if let Some(zone_id) = numeric_spec_zone(spec)? {
                usize::from(zone_id)
                    .checked_sub(1)
                    .filter(|index| *index < building.zones.len())
                    .ok_or_else(|| {
                        HpxmlError::Parse(
                            format!(
                                "zone-bound HVAC validation: equipment '{}' targets zone {} which is not modelled",
                                spec.effective_instance_name(),
                                zone_id
                            )
                            .into(),
                        )
                    })?
            } else {
                continue;
            };
            let zone_key = building.zones[zone_index].key.clone();
            let zone_id = u16::try_from(zone_index + 1).map_err(|_| {
                HpxmlError::Parse(format!("zone '{}' exceeds the u16 zone range", zone_key).into())
            })?;
            groups
                .entry(zone_key)
                .or_insert_with(|| (zone_id, Vec::new()))
                .1
                .push(idx);
        }
        for (zone_key, (zone_id, indices)) in groups {
            let fractions: Vec<(String, f64)> = indices
                .iter()
                .map(|&idx| {
                    let spec = &specs[idx];
                    (
                        spec.system_id
                            .clone()
                            .unwrap_or_else(|| spec.effective_instance_name().to_string()),
                        axis_fraction(spec, axis),
                    )
                })
                .collect();
            validate_aggregate_load_fraction(zone_id, axis, field, &fractions)?;
            if indices.len() > 1 {
                let label = if axis == "heating" {
                    "Heating"
                } else {
                    "Cooling"
                };
                let primaries = indices
                    .iter()
                    .filter(|&&idx| specs[idx].primary_role.as_deref() == Some(axis))
                    .count();
                if primaries != 1 {
                    let ids: Vec<&str> = indices
                        .iter()
                        .map(|&idx| {
                            specs[idx]
                                .system_id
                                .as_deref()
                                .unwrap_or(specs[idx].name.as_str())
                        })
                        .collect();
                    return Err(HpxmlError::SchemaValidation(ValidationError::new(
                        format!("Primary{label}System"),
                        format!(
                            "zone '{}' has {} {axis} systems ({ids:?}) but {}; exactly one system in a zone with multiple {axis} systems must be designated as primary",
                            zone_key,
                            indices.len(),
                            if primaries == 0 {
                                format!("no Primary{label}System designation names one of them")
                            } else {
                                format!("{primaries} systems are designated primary")
                            }
                        ),
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Validate the per-head zone bindings of every `Multi Head Mini Split` spec:
/// conditioned indoor zones, full `[1.0, 1.01]` load fractions on both axes,
/// and head-zone exclusivity against every other conditioning system.
pub fn validate_multi_head_hvac_bindings(
    building: &Building,
    specs: &[EquipmentSpec],
) -> std::result::Result<(), HpxmlError> {
    use hares_equipment::hvac::multi_head::config::{HEAD_FRACTION_MAX, HEAD_FRACTION_MIN};

    let mut composite_zones: std::collections::BTreeMap<ZoneKey, (String, String)> =
        std::collections::BTreeMap::new();
    for spec in specs {
        if !super::multi_head::is_multi_head_mini_split(&spec.name) {
            continue;
        }
        let heads = super::multi_head::multi_head_spec_heads(spec).map_err(|err| {
            HpxmlError::SchemaValidation(ValidationError::new(
                "MultiHeadMiniSplit",
                format!("equipment '{}': {err}", spec.effective_instance_name()),
            ))
        })?;
        for head in heads {
            let zone_index = building.zone_index_by_key(&head.zone_key).ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{}': head '{}' zone '{}' matches no declared zone",
                        spec.effective_instance_name(),
                        head.head_id,
                        head.zone_key
                    )
                    .into(),
                )
            })?;
            let zone = &building.zones[zone_index];
            if zone.kind != SpaceKind::Indoor {
                return Err(HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "zone '{}': a Multi Head Mini Split head requires a conditioned indoor zone",
                        head.zone_key
                    ),
                )));
            }
            if zone.conditioning != Conditioning::Conditioned {
                return Err(HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "zone '{}': a Multi Head Mini Split head requires a conditioned indoor zone",
                        head.zone_key
                    ),
                )));
            }
            for (axis, fraction) in [
                ("heating", head.fraction_heat_load_served),
                ("cooling", head.fraction_cool_load_served),
            ] {
                if !fraction.is_finite()
                    || !(HEAD_FRACTION_MIN..=HEAD_FRACTION_MAX).contains(&fraction)
                {
                    return Err(HpxmlError::SchemaValidation(ValidationError::new(
                        "MultiHeadMiniSplit",
                        format!(
                            "zone '{}': Multi Head Mini Split head '{}' declares {axis} load fraction {fraction}; v1 requires 1.0 on both axes",
                            head.zone_key, head.head_id
                        ),
                    )));
                }
            }
            if composite_zones
                .insert(
                    head.zone_key.clone(),
                    (
                        spec.effective_instance_name().to_string(),
                        head.head_id.clone(),
                    ),
                )
                .is_some()
            {
                return Err(HpxmlError::SchemaValidation(ValidationError::new(
                    "MultiHeadMiniSplit",
                    format!(
                        "zone '{}': a Multi Head Mini Split head shares the zone with another conditioning system; v1 supports only one conditioning system per head zone",
                        head.zone_key
                    ),
                )));
            }
        }
    }
    if composite_zones.is_empty() {
        return Ok(());
    }
    let spec_zone_index = |spec: &EquipmentSpec| -> std::result::Result<Option<usize>, HpxmlError> {
        if let Some(key) = spec.zone_key.as_ref() {
            let index = building.zone_index_by_key(key).ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "zone-bound HVAC validation: equipment '{}' references unknown zone '{}'",
                        spec.effective_instance_name(),
                        key
                    )
                    .into(),
                )
            })?;
            return Ok(Some(index));
        }
        let raw = match spec.parameters.get("zone_id") {
            None => None,
            Some(value) => {
                let id = value.as_f64().filter(|id| {
                    id.is_finite() && *id >= 1.0 && id.fract() == 0.0 && *id <= f64::from(u16::MAX)
                });
                let Some(id) = id else {
                    return Err(HpxmlError::Parse(
                        format!(
                            "equipment '{}' has malformed zone_id {value}",
                            spec.effective_instance_name()
                        )
                        .into(),
                    ));
                };
                Some(id as u16)
            }
        };
        let typed = spec
            .typed_config
            .as_ref()
            .map(hares_equipment::EquipmentConfig::zone_id)
            .transpose()
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{}' zone_id could not be read: {err}",
                        spec.effective_instance_name()
                    )
                    .into(),
                )
            })?
            .flatten()
            .map(|zone| zone.0);
        let zone_id = raw.or(typed);
        Ok(zone_id.and_then(|id| {
            usize::from(id)
                .checked_sub(1)
                .filter(|index| *index < building.zones.len())
        }))
    };
    for spec in specs {
        if super::multi_head::is_multi_head_mini_split(&spec.name)
            || spec.hvac_is_backup
            || (!is_heating_equipment(&spec.name) && !is_cooling_equipment(&spec.name))
        {
            continue;
        }
        let Some(zone_index) = spec_zone_index(spec)? else {
            continue;
        };
        let zone_key = &building.zones[zone_index].key;
        if composite_zones.contains_key(zone_key) {
            return Err(HpxmlError::SchemaValidation(ValidationError::new(
                "MultiHeadMiniSplit",
                format!(
                    "zone '{zone_key}': a Multi Head Mini Split head shares the zone with another conditioning system; v1 supports only one conditioning system per head zone"
                ),
            )));
        }
    }
    Ok(())
}
