//! Shared blower design airflow resolution across paired forced-air equipment.
//!
//! A heating and cooling unit that share one air handler run against one
//! physical blower. `Q_design = max(Q_heat_max, Q_cool_max)` is resolved once
//! from the final merged configs immediately before equipment construction,
//! using only explicit physical pairing identities: a paired heat pump's
//! shared system identifier (or its deterministic element token) and a
//! furnace plus central air conditioner sharing a distribution system
//! reference. An explicit caller `design_airflow_m3_s` always wins.

use std::collections::BTreeMap;

use hares_equipment::hvac::{
    AIRFLOW_CENTRAL_AC_M3_S_PER_W, AIRFLOW_HEATING_M3_S_PER_W, AIRFLOW_MSHP_COOLING_M3_S_PER_W,
    AIRFLOW_ROOM_AC_M3_S_PER_W, CC_CHARGE_DEFECT,
};
use hares_equipment::{ConfigPayload, Equipment, EquipmentConfig, SharedAirflowInfo};
use hares_input::{EquipmentSpec, HvacStageTable};
use serde_json::{Map, Value};

/// One non-registry equipment config prepared for construction, carrying the
/// stage table derived from the same effective config.
pub(crate) struct PreparedAirflowConfig {
    pub spec_index: usize,
    pub config: EquipmentConfig,
    pub stage_table: Option<HvacStageTable>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AirflowRole {
    HeatPumpHeater,
    HeatPumpCooler,
    Furnace,
    CentralAc,
    Other,
}

impl AirflowRole {
    fn for_class(class: &str) -> Self {
        match class {
            "ASHP Heater" | "MSHP Heater" | "GSHP Heater" | "WSHP Heater" => Self::HeatPumpHeater,
            "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler" | "WSHP Cooler" => Self::HeatPumpCooler,
            "Gas Furnace" | "Electric Furnace" => Self::Furnace,
            "Air Conditioner" => Self::CentralAc,
            _ => Self::Other,
        }
    }
}

pub(crate) struct AirflowCandidate {
    role: AirflowRole,
    own_max_airflow_m3_s: Option<f64>,
    has_explicit: bool,
    configured_design_airflow_m3_s: Option<f64>,
    hp_pair_key: Option<String>,
    distribution_key: Option<String>,
    is_backup: bool,
}

/// The resolved design airflow of every candidate plus whether the pair
/// resolution derived its value (so the spec path can write it onto the
/// effective config before construction).
pub(crate) struct AirflowResolution {
    effective: Vec<Option<f64>>,
    apply_derived: Vec<bool>,
}

impl AirflowResolution {
    pub(crate) fn effective(&self) -> &[Option<f64>] {
        &self.effective
    }
}

fn uses_shared_role(role: AirflowRole) -> bool {
    matches!(
        role,
        AirflowRole::HeatPumpHeater
            | AirflowRole::HeatPumpCooler
            | AirflowRole::Furnace
            | AirflowRole::CentralAc
    )
}

fn typed_object(config: &EquipmentConfig) -> Option<&Map<String, Value>> {
    match &config.payload {
        ConfigPayload::Typed {
            data: Value::Object(data),
            ..
        } => Some(data),
        _ => None,
    }
}

fn default_airflow_m3_s_per_w(class: &str) -> f64 {
    match class {
        "Room AC" => AIRFLOW_ROOM_AC_M3_S_PER_W,
        "MSHP Cooler" => AIRFLOW_MSHP_COOLING_M3_S_PER_W,
        "Air Conditioner" | "ASHP Cooler" | "GSHP Cooler" | "WSHP Cooler" => {
            AIRFLOW_CENTRAL_AC_M3_S_PER_W
        }
        _ => AIRFLOW_HEATING_M3_S_PER_W,
    }
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn airflow_m3_s_per_w(class: &str, data: &Map<String, Value>) -> f64 {
    if let Some(v) = positive_f64(data.get("airflow_m3_s_per_w")) {
        return v;
    }
    if let Some(v) = positive_f64(data.get("duct_airflow_m3_s_per_w")) {
        return v;
    }
    for container in ["ducts", "duct"] {
        if let Some(duct) = data.get(container).and_then(Value::as_object) {
            for key in ["duct_airflow_m3_s_per_w", "airflow_m3_s_per_w"] {
                if let Some(v) = positive_f64(duct.get(key)) {
                    return v;
                }
            }
        }
    }
    default_airflow_m3_s_per_w(class)
}

fn max_stage_capacity_w(
    class: &str,
    data: &Map<String, Value>,
    stage_table: Option<&HvacStageTable>,
) -> Option<f64> {
    let role = AirflowRole::for_class(class);
    if role == AirflowRole::Furnace {
        // A furnace's rated scalar remains its delivered capacity even when
        // a separate control ladder is present, so both contribute to own max.
        let stage_max = data
            .get("stage_heating_capacities_w")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .reduce(f64::max);
        let rated = positive_f64(data.get("capacity_w"));
        return stage_max.into_iter().chain(rated).reduce(f64::max);
    }
    if let Some(table) = stage_table
        && let Some(stages) = table.stage_capacities_w.as_ref().filter(|s| !s.is_empty())
        && let Some(max) = stages
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .reduce(f64::max)
    {
        return Some(max);
    }
    let (stage_key, scalar_key) = match role {
        AirflowRole::HeatPumpHeater => ("stage_heating_capacities_w", "heating_capacity_w"),
        AirflowRole::HeatPumpCooler => ("stage_cooling_capacities_w", "cooling_capacity_w"),
        AirflowRole::Furnace => ("stage_heating_capacities_w", "capacity_w"),
        AirflowRole::CentralAc | AirflowRole::Other => ("stage_capacities_w", "capacity_w"),
    };
    if let Some(stages) = data.get(stage_key).and_then(Value::as_array)
        && let Some(max) = stages
            .iter()
            .filter_map(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .reduce(f64::max)
    {
        return Some(max);
    }
    data.get(scalar_key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn own_max_airflow_m3_s(
    class: &str,
    role: AirflowRole,
    data: &Map<String, Value>,
    stage_table: Option<&HvacStageTable>,
) -> Option<f64> {
    let max_capacity_w = max_stage_capacity_w(class, data, stage_table)?;
    let charge_defect_ratio = data
        .get("charge_defect_ratio")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let capacity_w = if role == AirflowRole::Furnace {
        max_capacity_w
    } else {
        max_capacity_w * (1.0 + CC_CHARGE_DEFECT * charge_defect_ratio)
    };
    let airflow = capacity_w * airflow_m3_s_per_w(class, data);
    (airflow.is_finite() && airflow > 0.0).then_some(airflow)
}

fn heat_pump_pair_key(spec: &EquipmentSpec, data: &Map<String, Value>) -> Option<String> {
    // Programmatic pairing is declared on the effective config, so an
    // unrelated source-system label must not hide it. HPXML stamps the same
    // identity in both places (or uses this field's deterministic token).
    if let Some(pair_id) = data
        .get("compressor_pair_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Some(pair_id.to_string());
    }
    spec.system_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn distribution_key(spec: &EquipmentSpec) -> Option<String> {
    spec.distribution_system_idref
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn candidate_for(
    spec: &EquipmentSpec,
    config: &EquipmentConfig,
    stage_table: Option<&HvacStageTable>,
) -> AirflowCandidate {
    let role = AirflowRole::for_class(&spec.name);
    let Some(data) = typed_object(config) else {
        return AirflowCandidate {
            role,
            own_max_airflow_m3_s: None,
            has_explicit: false,
            configured_design_airflow_m3_s: None,
            hp_pair_key: None,
            distribution_key: None,
            is_backup: spec.hvac_is_backup,
        };
    };
    let has_explicit = data
        .get("design_airflow_m3_s")
        .is_some_and(|value| !value.is_null());
    let configured_design_airflow_m3_s = positive_f64(data.get("design_airflow_m3_s"));
    // HPXML resolution retains zero-fraction equipment specs. An inactive
    // axis has no operation to share this unit's air handler.
    let operating_axis_active = match role {
        AirflowRole::HeatPumpHeater => {
            data.get("fraction_heating_load_served")
                .and_then(Value::as_f64)
                .unwrap_or(1.0)
                > 0.0
        }
        AirflowRole::HeatPumpCooler => {
            data.get("fraction_cooling_load_served")
                .and_then(Value::as_f64)
                .unwrap_or(1.0)
                > 0.0
        }
        AirflowRole::Furnace | AirflowRole::CentralAc => {
            data.get("fraction_load_served")
                .and_then(Value::as_f64)
                .unwrap_or(1.0)
                > 0.0
        }
        AirflowRole::Other => false,
    };
    AirflowCandidate {
        role,
        own_max_airflow_m3_s: own_max_airflow_m3_s(&spec.name, role, data, stage_table),
        has_explicit,
        configured_design_airflow_m3_s,
        hp_pair_key: operating_axis_active
            .then(|| heat_pump_pair_key(spec, data))
            .flatten(),
        distribution_key: (operating_axis_active
            && matches!(role, AirflowRole::Furnace | AirflowRole::CentralAc))
        .then(|| distribution_key(spec))
        .flatten(),
        is_backup: spec.hvac_is_backup,
    }
}

/// Build a candidate from the metadata an initialized forced-air unit owns.
pub(crate) fn candidate_for_equipment(
    equipment: &dyn Equipment,
    info: &SharedAirflowInfo,
) -> Option<AirflowCandidate> {
    let class = equipment.descriptor().equipment_type.as_ref();
    let role = AirflowRole::for_class(class);
    if !uses_shared_role(role) {
        return None;
    }
    let operating_axis_active = equipment.hvac_load_fraction().unwrap_or(1.0) > 0.0;
    let compressor_id = equipment
        .compressor_pair_id()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let hp_pair_key = (operating_axis_active
        && matches!(
            role,
            AirflowRole::HeatPumpHeater | AirflowRole::HeatPumpCooler
        ))
    .then(|| {
        compressor_id.or_else(|| {
            info.source_system_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
    })
    .flatten();
    let distribution_key = (operating_axis_active
        && matches!(role, AirflowRole::Furnace | AirflowRole::CentralAc))
    .then(|| {
        info.distribution_system_idref
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    })
    .flatten();
    let configured = info
        .configured_design_airflow_m3_s
        .filter(|v| v.is_finite() && *v > 0.0);
    Some(AirflowCandidate {
        role,
        own_max_airflow_m3_s: info
            .own_max_airflow_m3_s
            .filter(|v| v.is_finite() && *v > 0.0),
        has_explicit: info.configured_design_airflow_m3_s.is_some(),
        configured_design_airflow_m3_s: configured,
        hp_pair_key,
        distribution_key,
        is_backup: equipment.hvac_is_backup(),
    })
}

/// The unit's standalone design airflow: its explicit override when set,
/// otherwise its own maximum primary-stage airflow.
pub(crate) fn standalone_candidate_airflow(candidate: &AirflowCandidate) -> Option<f64> {
    if !uses_shared_role(candidate.role) {
        return None;
    }
    candidate
        .configured_design_airflow_m3_s
        .or(candidate.own_max_airflow_m3_s)
}

/// Resolve shared design airflow across the candidate set without touching
/// another unit's config. Unpaired units keep their explicit override or own
/// maximum.
pub(crate) fn resolve_candidates(candidates: &[AirflowCandidate]) -> AirflowResolution {
    let mut effective: Vec<Option<f64>> = candidates
        .iter()
        .map(|candidate| {
            if uses_shared_role(candidate.role) {
                candidate
                    .configured_design_airflow_m3_s
                    .or(candidate.own_max_airflow_m3_s)
            } else {
                None
            }
        })
        .collect();
    let mut apply_derived = vec![false; candidates.len()];

    let mut heat_pumps: BTreeMap<String, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    let mut distribution_pairs: BTreeMap<String, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let role = candidate.role;
        if let Some(key) = &candidate.hp_pair_key {
            let entry = heat_pumps.entry(key.clone()).or_default();
            match role {
                AirflowRole::HeatPumpHeater => entry.0.push(index),
                AirflowRole::HeatPumpCooler => entry.1.push(index),
                _ => {}
            }
        }
        if let Some(key) = &candidate.distribution_key {
            let entry = distribution_pairs.entry(key.clone()).or_default();
            match role {
                AirflowRole::Furnace if !candidate.is_backup => entry.0.push(index),
                AirflowRole::CentralAc => entry.1.push(index),
                _ => {}
            }
        }
    }

    let mut pair_apply = |first: usize, second: usize| {
        let (Some(first_flow), Some(second_flow)) = (
            candidates[first].own_max_airflow_m3_s,
            candidates[second].own_max_airflow_m3_s,
        ) else {
            return;
        };
        let shared = first_flow.max(second_flow);
        for index in [first, second] {
            if !candidates[index].has_explicit {
                effective[index] = Some(shared);
                apply_derived[index] = true;
            }
        }
    };
    for (heaters, coolers) in heat_pumps.values() {
        if let ([heater], [cooler]) = (heaters.as_slice(), coolers.as_slice()) {
            pair_apply(*heater, *cooler);
        }
    }
    for (furnaces, coolers) in distribution_pairs.values() {
        if let ([furnace], [cooler]) = (furnaces.as_slice(), coolers.as_slice()) {
            pair_apply(*furnace, *cooler);
        }
    }
    AirflowResolution {
        effective,
        apply_derived,
    }
}

fn set_derived_design_airflow(config: &mut EquipmentConfig, design_airflow_m3_s: f64) {
    if let ConfigPayload::Typed {
        data: Value::Object(data),
        ..
    } = &mut config.payload
        && !data
            .get("design_airflow_m3_s")
            .is_some_and(|value| !value.is_null())
    {
        data.insert(
            "design_airflow_m3_s".to_string(),
            Value::from(design_airflow_m3_s),
        );
    }
}

fn candidates_for(
    specs: &[EquipmentSpec],
    configs: &[PreparedAirflowConfig],
) -> Vec<AirflowCandidate> {
    configs
        .iter()
        .map(|prepared| {
            let spec = &specs[prepared.spec_index];
            candidate_for(spec, &prepared.config, prepared.stage_table.as_ref())
        })
        .collect()
}

/// Write a pair-derived airflow onto a config that carries no explicit
/// override. Called only where the resolution marked the value derived.
pub(crate) fn apply_derived_candidate_airflow(
    config: &mut EquipmentConfig,
    candidates: &[AirflowCandidate],
    resolution: &AirflowResolution,
    index: usize,
) {
    if candidates
        .get(index)
        .is_some_and(|candidate| !candidate.has_explicit)
        && resolution
            .apply_derived
            .get(index)
            .copied()
            .unwrap_or(false)
        && let Some(airflow) = resolution.effective.get(index).copied().flatten()
    {
        set_derived_design_airflow(config, airflow);
    }
}

/// Resolve the shared design airflow across the final effective configs and
/// write it onto paired units that carry no explicit override.
pub(crate) fn resolve_shared_design_airflow(
    specs: &[EquipmentSpec],
    configs: &mut [PreparedAirflowConfig],
) {
    let candidates = candidates_for(specs, configs);
    let resolution = resolve_candidates(&candidates);
    for (index, prepared) in configs.iter_mut().enumerate() {
        apply_derived_candidate_airflow(&mut prepared.config, &candidates, &resolution, index);
    }
}

/// Build the candidate for one spec-backed unit whose effective config and
/// stage table are already computed.
pub(crate) fn candidate_for_spec(
    spec: &EquipmentSpec,
    config: &EquipmentConfig,
    stage_table: Option<&HvacStageTable>,
) -> AirflowCandidate {
    candidate_for(spec, config, stage_table)
}

/// Whether `class` participates in shared forced-air blower design-airflow
/// resolution (paired heat pumps, furnaces, and central air conditioners).
pub(crate) fn uses_shared_airflow_resolution(class: &str) -> bool {
    uses_shared_role(AirflowRole::for_class(class))
}

/// Resolve shared blower design airflow across a prospective live roster and
/// return each forced-air HVAC entry's effective design airflow [m^3/s]
/// (`None` for non-forced-air equipment). Unlike the assembly entry point,
/// this also reports the unit's own maximum airflow when no pair sets a
/// shared value, so a live change can revert a previously paired unit that
/// lost its companion to its own maximum. `configs` is mutated exactly as
/// [`resolve_shared_design_airflow`] mutates it.
pub(crate) fn resolve_live_shared_design_airflow(
    specs: &[EquipmentSpec],
    configs: &mut [PreparedAirflowConfig],
) -> Vec<Option<f64>> {
    let candidates = candidates_for(specs, configs);
    let resolution = resolve_candidates(&candidates);
    for (index, prepared) in configs.iter_mut().enumerate() {
        apply_derived_candidate_airflow(&mut prepared.config, &candidates, &resolution, index);
    }
    resolution.effective
}

#[cfg(test)]
mod tests {
    use hares_types::FuelType;
    use serde_json::json;

    use super::*;

    fn spec(
        name: &str,
        system_id: Option<&str>,
        distribution_system_idref: Option<&str>,
        is_backup: bool,
    ) -> EquipmentSpec {
        EquipmentSpec {
            name: name.to_string(),
            instance_name: None,
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            typed_overrides: Map::new(),
            zip_params: None,
            typed_config: None,
            system_id: system_id.map(str::to_string),
            distribution_system_idref: distribution_system_idref.map(str::to_string),
            related_hvac_idref: None,
            primary_role: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: is_backup,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn typed_config(name: &str, data: Value) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            name.to_string(),
            name.to_string(),
            ConfigPayload::Typed {
                type_name: "Test".to_string(),
                version: 1,
                data,
            },
        )
    }

    fn prepared(spec_index: usize, config: EquipmentConfig) -> PreparedAirflowConfig {
        PreparedAirflowConfig {
            spec_index,
            config,
            stage_table: None,
        }
    }

    fn design_airflow(config: &EquipmentConfig) -> Option<f64> {
        match &config.payload {
            ConfigPayload::Typed {
                data: Value::Object(data),
                ..
            } => data.get("design_airflow_m3_s").and_then(Value::as_f64),
            _ => None,
        }
    }

    fn heater_json(pair_id: Option<&str>, capacity_w: f64) -> Value {
        json!({
            "heating_capacity_w": capacity_w,
            "airflow_m3_s_per_w": 0.001,
            "compressor_pair_id": pair_id,
            "backup_capacity_w": 999_999.0,
        })
    }

    fn cooler_json(pair_id: Option<&str>, capacity_w: f64) -> Value {
        json!({
            "cooling_capacity_w": capacity_w,
            "airflow_m3_s_per_w": 0.001,
            "compressor_pair_id": pair_id,
            "economizer": {
                "changeover_setpoint_c": 10.0,
                "damper": {
                    "minimum_oa_flow_m3_s": 0.0,
                    "design_oa_flow_m3_s": 999.0,
                },
            },
        })
    }

    fn furnace_json(capacity_w: f64, airflow_m3_s_per_w: f64) -> Value {
        json!({
            "capacity_w": capacity_w,
            "ducts": {"duct_airflow_m3_s_per_w": airflow_m3_s_per_w},
        })
    }

    fn central_ac_json(capacity_w: f64, airflow_m3_s_per_w: f64) -> Value {
        json!({
            "capacity_w": capacity_w,
            "airflow_m3_s_per_w": airflow_m3_s_per_w,
        })
    }

    #[test]
    fn paired_heat_pumps_share_the_larger_primary_airflow_and_ignore_backup_and_economizer() {
        let specs = vec![
            spec("ASHP Heater", Some("HP1"), None, false),
            spec("ASHP Cooler", Some("HP1"), None, false),
        ];
        let mut configs = vec![
            prepared(0, typed_config("heater", heater_json(None, 1_000.0))),
            prepared(1, typed_config("cooler", cooler_json(None, 2_000.0))),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(2.0));
        assert_eq!(design_airflow(&configs[1].config), Some(2.0));
    }

    #[test]
    fn furnace_and_central_ac_pair_by_unique_distribution_reference() {
        let specs = vec![
            spec("Gas Furnace", Some("F1"), Some("DIST1"), false),
            spec("Air Conditioner", Some("AC1"), Some("DIST1"), false),
            spec("Gas Furnace", Some("F-BACKUP"), Some("DIST1"), true),
        ];
        let mut configs = vec![
            prepared(0, typed_config("furnace", furnace_json(10_000.0, 0.0001))),
            prepared(1, typed_config("ac", central_ac_json(8_000.0, 0.0003))),
            prepared(2, typed_config("backup", furnace_json(500_000.0, 0.01))),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(2.4));
        assert_eq!(design_airflow(&configs[1].config), Some(2.4));
        assert_eq!(design_airflow(&configs[2].config), None);
    }

    #[test]
    fn ashp_mini_split_pair_uses_the_expanded_primary_ladder() {
        let mut specs = vec![
            spec("ASHP Heater", Some("HP1"), None, false),
            spec("ASHP Cooler", Some("HP1"), None, false),
        ];
        for (index, capacity_key) in ["heating_capacity_w", "cooling_capacity_w"]
            .into_iter()
            .enumerate()
        {
            specs[index]
                .parameters
                .insert("is_mini_split".to_string(), json!(true));
            specs[index]
                .parameters
                .insert("speed_control_mode".to_string(), json!("variable_speed"));
            specs[index]
                .parameters
                .insert(capacity_key.to_string(), json!(1_000.0));
        }
        let stage_tables = specs
            .iter()
            .map(|spec| HvacStageTable::from_spec(spec).expect("stage table resolves"))
            .collect::<Vec<_>>();
        let mut heater = heater_json(Some("HP1"), 1_000.0);
        heater["is_mini_split"] = json!(true);
        heater["speed_control_mode"] = json!("VariableSpeedIdeal");
        let mut cooler = cooler_json(Some("HP1"), 1_000.0);
        cooler["is_mini_split"] = json!(true);
        cooler["speed_control_mode"] = json!("VariableSpeedIdeal");
        let mut configs = vec![
            PreparedAirflowConfig {
                spec_index: 0,
                config: typed_config("heater", heater),
                stage_table: stage_tables[0].clone(),
            },
            PreparedAirflowConfig {
                spec_index: 1,
                config: typed_config("cooler", cooler),
                stage_table: stage_tables[1].clone(),
            },
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(1.2));
        assert_eq!(design_airflow(&configs[1].config), Some(1.2));
    }

    #[test]
    fn furnace_pairing_covers_rated_capacity_and_the_stage_ladder() {
        let specs = vec![
            spec("Gas Furnace", Some("F1"), Some("DIST1"), false),
            spec("Air Conditioner", Some("AC1"), Some("DIST1"), false),
        ];
        let mut furnace = furnace_json(12_000.0, 0.001);
        furnace["stage_heating_capacities_w"] = json!([6_500.0, 10_000.0]);
        let mut configs = vec![
            prepared(0, typed_config("furnace", furnace)),
            prepared(1, typed_config("ac", central_ac_json(11_000.0, 0.001))),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(12.0));
        assert_eq!(design_airflow(&configs[1].config), Some(12.0));
    }

    #[test]
    fn ambiguous_distribution_reference_and_missing_identity_do_not_pair() {
        let specs = vec![
            spec("Gas Furnace", Some("F1"), Some("DIST1"), false),
            spec("Gas Furnace", Some("F2"), Some("DIST1"), false),
            spec("Air Conditioner", Some("AC1"), Some("DIST1"), false),
            spec("Gas Furnace", Some("F3"), None, false),
            spec("Air Conditioner", Some("AC2"), None, false),
        ];
        let mut configs = vec![
            prepared(0, typed_config("furnace1", furnace_json(10_000.0, 0.0001))),
            prepared(1, typed_config("furnace2", furnace_json(12_000.0, 0.0001))),
            prepared(2, typed_config("ac", central_ac_json(8_000.0, 0.0003))),
            prepared(3, typed_config("furnace3", furnace_json(10_000.0, 0.0001))),
            prepared(4, typed_config("ac2", central_ac_json(8_000.0, 0.0003))),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        for config in &configs {
            assert_eq!(
                design_airflow(&config.config),
                None,
                "ambiguous or unidentified systems must fall back to their own max"
            );
        }
    }

    #[test]
    fn programmatic_heat_pumps_pair_by_compressor_id_when_system_ids_differ() {
        let specs = vec![
            spec("ASHP Heater", Some("heating-system"), None, false),
            spec("ASHP Cooler", Some("cooling-system"), None, false),
        ];
        let mut configs = vec![
            prepared(
                0,
                typed_config("heater", heater_json(Some("shared-compressor"), 1_000.0)),
            ),
            prepared(
                1,
                typed_config("cooler", cooler_json(Some("shared-compressor"), 2_000.0)),
            ),
        ];

        resolve_shared_design_airflow(&specs, &mut configs);

        assert_eq!(design_airflow(&configs[0].config), Some(2.0));
        assert_eq!(design_airflow(&configs[1].config), Some(2.0));
    }

    #[test]
    fn heat_pump_pair_uses_the_deterministic_token_and_rejects_duplicate_axes() {
        let specs = vec![
            spec("ASHP Heater", None, None, false),
            spec("ASHP Cooler", None, None, false),
        ];
        let mut configs = vec![
            prepared(
                0,
                typed_config("heater", heater_json(Some("hpxml_heat_pump_0"), 1_000.0)),
            ),
            prepared(
                1,
                typed_config("cooler", cooler_json(Some("hpxml_heat_pump_0"), 2_000.0)),
            ),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(2.0));
        assert_eq!(design_airflow(&configs[1].config), Some(2.0));

        let duplicate_specs = vec![
            spec("ASHP Heater", Some("HP1"), None, false),
            spec("ASHP Heater", Some("HP1"), None, false),
            spec("ASHP Cooler", Some("HP1"), None, false),
        ];
        let mut duplicate_configs = vec![
            prepared(0, typed_config("heater1", heater_json(None, 1_000.0))),
            prepared(1, typed_config("heater2", heater_json(None, 1_000.0))),
            prepared(2, typed_config("cooler", cooler_json(None, 2_000.0))),
        ];
        resolve_shared_design_airflow(&duplicate_specs, &mut duplicate_configs);
        for config in &duplicate_configs {
            assert_eq!(
                design_airflow(&config.config),
                None,
                "duplicate same-axis heat-pump identities must not pair"
            );
        }
    }

    #[test]
    fn heat_pump_with_an_inactive_axis_does_not_pair() {
        for inactive_axis in ["heating", "cooling"] {
            let specs = vec![
                spec("ASHP Heater", Some("HP1"), None, false),
                spec("ASHP Cooler", Some("HP1"), None, false),
            ];
            let mut heater = heater_json(None, 1_000.0);
            let mut cooler = cooler_json(None, 2_000.0);
            if inactive_axis == "heating" {
                heater["fraction_heating_load_served"] = json!(0.0);
            } else {
                cooler["fraction_cooling_load_served"] = json!(0.0);
            }
            let mut configs = vec![
                prepared(0, typed_config("heater", heater)),
                prepared(1, typed_config("cooler", cooler)),
            ];
            resolve_shared_design_airflow(&specs, &mut configs);
            for config in &configs {
                assert_eq!(
                    design_airflow(&config.config),
                    None,
                    "a heat pump whose {inactive_axis} axis is inactive is not a paired air handler"
                );
            }
        }
    }

    #[test]
    fn furnace_and_ac_with_an_inactive_axis_do_not_pair() {
        for inactive_axis in ["heating", "cooling"] {
            let specs = vec![
                spec("Gas Furnace", Some("F1"), Some("DIST1"), false),
                spec("Air Conditioner", Some("AC1"), Some("DIST1"), false),
            ];
            let mut furnace = furnace_json(1_000.0, 0.001);
            let mut ac = central_ac_json(2_000.0, 0.001);
            if inactive_axis == "heating" {
                furnace["fraction_load_served"] = json!(0.0);
            } else {
                ac["fraction_load_served"] = json!(0.0);
            }
            let mut configs = vec![
                prepared(0, typed_config("furnace", furnace)),
                prepared(1, typed_config("ac", ac)),
            ];
            resolve_shared_design_airflow(&specs, &mut configs);
            for config in &configs {
                assert_eq!(
                    design_airflow(&config.config),
                    None,
                    "a system whose {inactive_axis} axis is inactive is not a paired air handler"
                );
            }
        }
    }

    #[test]
    fn explicit_design_airflow_is_preserved_on_its_side_of_a_pair() {
        let specs = vec![
            spec("ASHP Heater", Some("HP1"), None, false),
            spec("ASHP Cooler", Some("HP1"), None, false),
        ];
        let mut cooler = cooler_json(None, 2_000.0);
        cooler["design_airflow_m3_s"] = json!(3.5);
        let mut configs = vec![
            prepared(0, typed_config("heater", heater_json(None, 1_000.0))),
            prepared(1, typed_config("cooler", cooler)),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        assert_eq!(design_airflow(&configs[0].config), Some(2.0));
        assert_eq!(design_airflow(&configs[1].config), Some(3.5));
    }

    #[test]
    fn two_pairs_in_one_zone_resolve_independently() {
        let specs = vec![
            spec("ASHP Heater", Some("HP-A"), None, false),
            spec("ASHP Cooler", Some("HP-A"), None, false),
            spec("ASHP Heater", Some("HP-B"), None, false),
            spec("ASHP Cooler", Some("HP-B"), None, false),
            spec("Gas Furnace", Some("F-A"), Some("DIST-A"), false),
            spec("Air Conditioner", Some("AC-A"), Some("DIST-A"), false),
            spec("Gas Furnace", Some("F-B"), Some("DIST-B"), false),
            spec("Air Conditioner", Some("AC-B"), Some("DIST-B"), false),
        ];
        let mut configs = vec![
            prepared(0, typed_config("h-a", heater_json(None, 1_000.0))),
            prepared(1, typed_config("c-a", cooler_json(None, 2_000.0))),
            prepared(2, typed_config("h-b", heater_json(None, 3_000.0))),
            prepared(3, typed_config("c-b", cooler_json(None, 4_000.0))),
            prepared(4, typed_config("f-a", furnace_json(1_000.0, 0.001))),
            prepared(5, typed_config("ac-a", central_ac_json(2_000.0, 0.001))),
            prepared(6, typed_config("f-b", furnace_json(3_000.0, 0.001))),
            prepared(7, typed_config("ac-b", central_ac_json(4_000.0, 0.001))),
        ];
        resolve_shared_design_airflow(&specs, &mut configs);
        for (index, expected) in [
            (0, Some(2.0)),
            (1, Some(2.0)),
            (2, Some(4.0)),
            (3, Some(4.0)),
            (4, Some(2.0)),
            (5, Some(2.0)),
            (6, Some(4.0)),
            (7, Some(4.0)),
        ] {
            assert_eq!(
                design_airflow(&configs[index].config),
                expected,
                "pair member {index} must keep its own pair's shared design airflow"
            );
        }
    }
}
