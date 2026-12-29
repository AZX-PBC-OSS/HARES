//! Manifest, synthetic-TOML, and platform materialization of
//! `[[mini_split_systems]]` declarations into resolved superset specs.

use hares_types::{Conditioning, FuelType, HaresError, SpaceKind, Warning, ZoneKey};
use serde_json::{Map, Value, json};

use super::ZoneManifest;
use crate::defaults::DefaultsStore;
use crate::hpxml::multi_head::{
    MULTI_HEAD_MINI_SPLIT_NAME, RawHead, building_composite_control_metadata,
    building_head_setpoint, raw_axis_value, raw_head_value,
};

fn identity_matches(spec: &crate::EquipmentSpec, identity: &str) -> bool {
    spec.system_id.as_deref() == Some(identity)
        || spec.effective_instance_name() == identity
        || spec.name == identity
}

/// Materialize every manifest `[[mini_split_systems]]` declaration into one
/// resolved `Multi Head Mini Split` equipment spec.
///
/// The whole batch is staged before mutating `specs` or `warnings`: an error
/// on any entry leaves both unchanged.
pub fn apply_manifest_mini_split_systems(
    manifest: Option<&ZoneManifest>,
    building: &crate::Building,
    specs: &mut Vec<crate::EquipmentSpec>,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    if manifest.mini_split_systems.is_empty() {
        return Ok(());
    }
    let mut staged_specs = Vec::with_capacity(manifest.mini_split_systems.len());
    let mut staged_warnings: Vec<Warning> = Vec::new();
    for system in &manifest.mini_split_systems {
        let identity = system.equipment.trim().to_string();
        if identity.is_empty() {
            return Err(HaresError::Dwelling(
                "mini_split_systems entry must name the equipment it declares".to_string(),
            ));
        }
        if specs
            .iter()
            .chain(staged_specs.iter())
            .any(|spec| identity_matches(spec, &identity))
        {
            return Err(HaresError::Dwelling(format!(
                "mini_split_systems entry '{identity}' duplicates an existing equipment identity"
            )));
        }
        let mut parsed_heads: Vec<(u16, RawHead)> = Vec::with_capacity(system.heads.len());
        for head in &system.heads {
            let index = building.zone_index_by_key(&head.zone_key).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "mini_split_systems entry '{identity}': head '{}' references unknown zone '{}'",
                    head.head_id, head.zone_key
                ))
            })?;
            let zone = &building.zones[index];
            if zone.kind != SpaceKind::Indoor {
                return Err(HaresError::Dwelling(format!(
                    "mini_split_systems entry '{identity}': head '{}' zone '{}' is not an indoor zone",
                    head.head_id, head.zone_key
                )));
            }
            if zone.conditioning != Conditioning::Conditioned {
                return Err(HaresError::Dwelling(format!(
                    "mini_split_systems entry '{identity}': head '{}' zone '{}' is not a conditioned zone",
                    head.head_id, head.zone_key
                )));
            }
            let zone_id = u16::try_from(index + 1).map_err(|_| {
                HaresError::Dwelling(format!(
                    "zone '{}' exceeds the u16 zone range",
                    head.zone_key
                ))
            })?;
            let mut setpoint = head.setpoint.clone();
            if let Some(heat) = head.heating_setpoint_c {
                setpoint.heating_setpoint_c = Some(heat);
                setpoint.heating_setpoint_source = None;
            }
            if let Some(cool) = head.cooling_setpoint_c {
                setpoint.cooling_setpoint_c = Some(cool);
                setpoint.cooling_setpoint_source = None;
            }
            let manifest_zone = manifest.zone(&head.zone_key);
            let manifest_heating = manifest_zone.and_then(ZoneManifest::zone_heating_setpoint_c);
            let manifest_cooling = manifest_zone.and_then(ZoneManifest::zone_cooling_setpoint_c);
            let heating_resolved = setpoint.heating_setpoint_c.is_some()
                || setpoint.heating_setpoint_source.is_some()
                || manifest_heating.is_some();
            let cooling_resolved = setpoint.cooling_setpoint_c.is_some()
                || setpoint.cooling_setpoint_source.is_some()
                || manifest_cooling.is_some();
            let building_setpoint = if heating_resolved && cooling_resolved {
                None
            } else {
                Some(
                    building_head_setpoint(building, &head.zone_key).map_err(|err| {
                        HaresError::Dwelling(format!(
                            "mini_split_systems entry '{identity}': head '{}': {err}",
                            head.head_id
                        ))
                    })?,
                )
            };
            if setpoint.heating_setpoint_c.is_none() && setpoint.heating_setpoint_source.is_none() {
                if let Some(value) = manifest_heating {
                    setpoint.heating_setpoint_c = Some(value);
                } else if let Some(building_setpoint) = &building_setpoint {
                    setpoint.heating_setpoint_c = building_setpoint.heating_setpoint_c;
                    setpoint.heating_setpoint_source =
                        building_setpoint.heating_setpoint_source.clone();
                }
            }
            if setpoint.cooling_setpoint_c.is_none() && setpoint.cooling_setpoint_source.is_none() {
                if let Some(value) = manifest_cooling {
                    setpoint.cooling_setpoint_c = Some(value);
                } else if let Some(building_setpoint) = &building_setpoint {
                    setpoint.cooling_setpoint_c = building_setpoint.cooling_setpoint_c;
                    setpoint.cooling_setpoint_source =
                        building_setpoint.cooling_setpoint_source.clone();
                }
            }
            parsed_heads.push((
                zone_id,
                RawHead {
                    head_id: head.head_id.clone(),
                    zone_key: head.zone_key.clone(),
                    heating_capacity_w: head.heating_capacity_w,
                    cooling_capacity_w: head.cooling_capacity_w,
                    rated_shr: head.rated_shr,
                    fan_power_w: head.fan_power_w,
                    airflow_m3_s: head.airflow_m3_s,
                    fraction_heat_load_served: head.fraction_heat_load_served,
                    fraction_cool_load_served: head.fraction_cool_load_served,
                    setpoint,
                    deadband_c: head.deadband_c,
                    priority: head.priority,
                    latent_degradation_gamma: head.latent_degradation_gamma,
                },
            ));
        }
        parsed_heads.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.head_id.cmp(&b.1.head_id)));
        let ordered_heads: Vec<RawHead> = parsed_heads.into_iter().map(|(_, head)| head).collect();
        let head_zone_keys: Vec<ZoneKey> = ordered_heads
            .iter()
            .map(|head| head.zone_key.clone())
            .collect();
        let outdoor = &system.outdoor;
        if ordered_heads.len() < 2 {
            return Err(HaresError::Dwelling(format!(
                "mini_split_systems entry '{identity}': a Multi Head Mini Split requires at least two indoor heads; got {}",
                ordered_heads.len()
            )));
        }
        let (controller, reconciled) =
            building_composite_control_metadata(building, &head_zone_keys).map_err(|err| {
                HaresError::Dwelling(format!("mini_split_systems entry '{identity}': {err}"))
            })?;
        let mut params = Map::new();
        if let Some(controller) = controller {
            params.insert("hvac_controller".to_string(), controller);
        }
        if let Some(reconciled) = reconciled {
            params.insert("setpoints_reconciled".to_string(), reconciled);
        }
        let mut heads_value = Vec::with_capacity(ordered_heads.len());
        for head in &ordered_heads {
            heads_value.push(raw_head_value(head).map_err(|err| {
                HaresError::Dwelling(format!("mini_split_systems entry '{identity}': {err}"))
            })?);
        }
        params.insert("heads".to_string(), Value::Array(heads_value));
        params.insert(
            "cooling".to_string(),
            raw_axis_value(
                outdoor.cooling.rating,
                outdoor.cooling.rated_capacity_w,
                outdoor.cooling.vrf_sys_curve.clone(),
                outdoor.cooling.multispeed_stages.clone(),
            )
            .map_err(|err| {
                HaresError::Dwelling(format!("mini_split_systems entry '{identity}': {err}"))
            })?,
        );
        params.insert(
            "heating".to_string(),
            raw_axis_value(
                outdoor.heating.rating,
                outdoor.heating.rated_capacity_w,
                outdoor.heating.vrf_sys_curve.clone(),
                outdoor.heating.multispeed_stages.clone(),
            )
            .map_err(|err| {
                HaresError::Dwelling(format!("mini_split_systems entry '{identity}': {err}"))
            })?,
        );
        let mut insert_opt = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                params.insert(key.to_string(), value);
            }
        };
        insert_opt(
            "piping_correction_factor_cooling",
            outdoor.piping_correction_factor_cooling.map(|v| json!(v)),
        );
        insert_opt(
            "piping_correction_factor_heating",
            outdoor.piping_correction_factor_heating.map(|v| json!(v)),
        );
        if let Some(mode_priority) = &outdoor.mode_priority {
            insert_opt(
                "mode_priority",
                Some(serde_json::to_value(mode_priority).map_err(|err| {
                    HaresError::Dwelling(format!("mode_priority serialization failed: {err}"))
                })?),
            );
        }
        insert_opt(
            "min_mode_switch_time_s",
            outdoor.min_mode_switch_time_s.map(|v| json!(v)),
        );
        if let Some(policy) = outdoor.capacity_allocation_policy {
            insert_opt(
                "capacity_allocation_policy",
                Some(serde_json::to_value(policy).map_err(|err| {
                    HaresError::Dwelling(format!("allocation policy serialization failed: {err}"))
                })?),
            );
        }
        if let Some(defrost) = &outdoor.defrost {
            insert_opt(
                "defrost",
                Some(serde_json::to_value(defrost).map_err(|err| {
                    HaresError::Dwelling(format!("defrost serialization failed: {err}"))
                })?),
            );
        }
        insert_opt(
            "crankcase_heater_w",
            outdoor.crankcase_heater_w.map(|v| json!(v)),
        );
        insert_opt(
            "crankcase_max_temp_c",
            outdoor.crankcase_max_temp_c.map(|v| json!(v)),
        );
        if let Some(curve) = outdoor.crankcase_capacity_curve_coeffs {
            insert_opt("crankcase_capacity_curve_coeffs", Some(json!(curve)));
        }
        insert_opt("pan_heater_w", outdoor.pan_heater_w.map(|v| json!(v)));
        insert_opt(
            "pan_heater_temp_c",
            outdoor.pan_heater_temp_c.map(|v| json!(v)),
        );
        insert_opt(
            "design_combination_ratio",
            outdoor.design_combination_ratio.map(|v| json!(v)),
        );
        if let Some(curve) = &outdoor.cr_curve_cooling {
            insert_opt(
                "cr_curve_cooling",
                Some(serde_json::to_value(curve).map_err(|err| {
                    HaresError::Dwelling(format!("cr_curve_cooling serialization failed: {err}"))
                })?),
            );
        }
        if let Some(curve) = &outdoor.cr_curve_heating {
            insert_opt(
                "cr_curve_heating",
                Some(serde_json::to_value(curve).map_err(|err| {
                    HaresError::Dwelling(format!("cr_curve_heating serialization failed: {err}"))
                })?),
            );
        }
        insert_opt(
            "min_oat_compressor_cooling_c",
            outdoor.min_oat_compressor_cooling_c.map(|v| json!(v)),
        );
        insert_opt(
            "max_oat_heating_c",
            outdoor.max_oat_heating_c.map(|v| json!(v)),
        );
        insert_opt("num_compressors", outdoor.num_compressors.map(|v| json!(v)));
        insert_opt("heat_recovery", outdoor.heat_recovery.map(|v| json!(v)));
        if let Some(condenser) = outdoor.condenser_type {
            insert_opt(
                "condenser_type",
                Some(serde_json::to_value(condenser).map_err(|err| {
                    HaresError::Dwelling(format!("condenser_type serialization failed: {err}"))
                })?),
            );
        }
        insert_opt(
            "integrated_electric_backup",
            outdoor.integrated_electric_backup.map(|v| json!(v)),
        );
        insert_opt("continuous_fan", outdoor.continuous_fan.map(|v| json!(v)));
        insert_opt(
            "autosize_heating",
            outdoor.autosize_heating.map(|v| json!(v)),
        );
        insert_opt(
            "autosize_cooling",
            outdoor.autosize_cooling.map(|v| json!(v)),
        );

        let mut spec = crate::EquipmentSpec {
            name: MULTI_HEAD_MINI_SPLIT_NAME.to_string(),
            instance_name: Some(identity.clone()),
            fuel_type: FuelType::Electric,
            parameters: params,
            typed_overrides: Map::new(),
            zip_params: defaults.zip_params(MULTI_HEAD_MINI_SPLIT_NAME).cloned(),
            typed_config: None,
            system_id: Some(identity.clone()),
            zone_key: None,
            head_zone_keys,
            distribution_system_idref: None,
            related_hvac_idref: None,
            primary_role: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
        };
        let mut entry_warnings = Vec::new();
        crate::resolve_dx_spec_with_defaults(&mut spec, defaults, &mut entry_warnings).map_err(
            |err| HaresError::Equipment(format!("mini_split_systems entry '{identity}': {err}")),
        )?;
        staged_specs.push(spec);
        staged_warnings.extend(entry_warnings);
    }
    specs.extend(staged_specs);
    warnings.extend(staged_warnings);
    Ok(())
}
